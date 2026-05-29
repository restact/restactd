# REST/ACT Source Languages registry

A verb has a **source representation** (in some programming language) and an **executable
representation** (a WebAssembly component). This registry maps the source media type supplied on
`PUT …:verb/code` (via `Content-Type`) to its handling requirements (draft §Verb code,
[ADR-0010](../decisions/0010-language-agnostic-via-mime.md)). The `x-restact-verb.sourceMediaType`
field references this registry.

- Registration policy: **Specification Required** (see [`README.md`](README.md)).
- A server MUST be able to produce and execute the **`application/wasm`** representation. Support
  for any other source language is **OPTIONAL** and advertised via discovery; a server that does
  not support a supplied language MUST return `415`.
- For a non-`application/wasm` language, the server compiles or transpiles the source to a
  WebAssembly component at upload time and stores both representations. The resulting component MUST
  target one of the frozen `rest-act:plugin@0.1.0` worlds (`plugin` or `plugin-compose`).

## Registered languages

| Media type | Handling | Support | Status | Reference |
|---|---|---|---|---|
| `application/wasm` | Executed directly; the canonical executable representation. | **REQUIRED** | provisional | draft §Verb code |
| `text/javascript` | Transpiled/embedded to a component at upload time. | OPTIONAL | provisional | draft §Verb code |
| `text/x-rust` | Compiled to a `wasm32-wasip2` component at upload time (tier-1 guest SDK). | OPTIONAL | provisional | [`../../sdk/`](../../sdk/) |

## Notes

- The executable representation is always a WebAssembly component, so capability confinement and
  resource limits apply identically regardless of source language.
- Memory-unsafe source languages (e.g. C/C++ compiled to WebAssembly) do not gain memory safety
  within the verb's own linear memory; see draft §Security Considerations.

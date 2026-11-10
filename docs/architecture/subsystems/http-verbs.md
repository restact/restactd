---
slug: http-verbs
name: 'HTTP-shaped verbs: the response rules'
sources:
  - path: host/src/http_verb/mod.rs
  - path: host/src/http_verb/response.rs
  - path: spec/decisions/0161-http-shaped-verbs-in-the-reference-host.md
---

# HTTP-shaped verbs

An HTTP verb controls its own response status, a small set of header fields and its content type
(ADR-0161). The module `host/src/http_verb/` holds the host's side of that contract.

## Response rules

`response.rs` is pure: it takes the verb's record (kind, accessor name, redirect grant, the
operator's listed origins, the declared content types) and the response a verb assembled, and either
admits it or returns a `Refusal`. It has no executor dependency, so the engine and the edge call the
same functions. A refusal is answered `500 invalid-verb-response`, a registered code in
`host/src/http_util.rs` that no guest can raise (a registration records it as it is), and its
detail names the rule and the field, never the value the verb supplied.

- **Status.** `check_status` applies the baseline by kind (a function has `302`, an action `303`,
  each under a redirect grant), narrows it for the reserved accessor names, and refuses every other
  status with its reason. The detail of a wrong redirect says which of `302`/`303` applies.
- **Header fields.** Only `Content-Disposition`, `Cache-Control`, `Content-Language` and `Location`
  are admitted, each once, as visible ASCII, space and tab, and together at most 8192 bytes counting
  names. `Content-Disposition` is parsed and rebuilt by the host (an RFC 8187 `filename*` carries a
  non-ASCII name), never echoed. `Cache-Control` from a function holds only `no-store` and
  `must-revalidate`.
- **Location.** A path form is checked as text and then resolved with the `url` crate against the
  fixed placeholder origin `https://origin.invalid`, because the text check alone misses what a
  browser's parser does and the resolution alone misses other clients. The absolute form needs the
  `listed-origins` grant and an exact origin match.
- **One setter entry.** `validate_header` runs the allowlist, the value characters and the field's
  own rule, and returns the exact value to store. `check_response` returns the stored fields. The
  8192-byte total is checked twice: on the verb's raw values first, before any field is parsed,
  then on the stored values. Every path that emits a header (the engine, the edge, the isolation
  parent) emits the stored value: for `Content-Disposition`, the host's own build; for the others,
  the verb's validated text (`Cache-Control` trimmed).
- **Assembled checks.** `check_response` runs every field rule and the cross-field ones: a `204`
  has no body, `Location` comes only with `201`, `302` or `303`, and a `302` or `303` needs both a
  `Location` and a grant.

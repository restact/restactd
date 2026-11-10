---
slug: http-verbs
name: 'HTTP-shaped verbs and webhook verification'
sources:
  - path: host/src/http_verb/mod.rs
  - path: host/src/http_verb/webhook/mod.rs
  - path: host/src/http_verb/webhook/schemes.rs
  - path: spec/decisions/0161-http-shaped-verbs-in-the-reference-host.md
---

# HTTP-shaped verbs and webhook verification

Webhook verification (ADR-0161) lets a verb run only for a request whose signature the host
verified before the verb ran, under a registered scheme and a key from the secrets mount. The
verb never holds the key.

## Webhook schemes and the MAC

`host/src/http_verb/webhook/schemes.rs` is pure: it knows no executor, store or secrets backend,
so the whole check is unit-testable against the registry's vectors.

- `parse` reads a scheme's header fields in the draft's order: presence, then form, then the
  300-second window either side of the host's clock. It returns the signed content's prefix
  (a scheme's timestamp and message id as received) and the candidate MACs, decoded.
- `decode_key` turns the stored value into key bytes (`standard-webhooks` takes `whsec_` plus
  base64 or base64 alone; the others use the stored bytes) and refuses anything under 16 bytes.
- `verify` computes one HMAC-SHA256 over the prefix and the request content with `ring` and
  compares every candidate in constant time, as HMAC(tag, candidate) against HMAC(tag, tag),
  so a header of many candidates costs no extra pass over the body. It returns the computed MAC,
  the replay identity's input.

A repeated or non-text field is malformed. A signature of a bad form inside a header that
carries the element (Stripe `v1`, Standard Webhooks `v1`) never matches and ends as a mismatch.

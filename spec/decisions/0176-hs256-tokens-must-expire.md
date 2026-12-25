---
status: accepted
amends: [17]
summary: >-
  An HS256 token without exp is refused 401 on every path, the clock-unavailable guard always applies, and
  RESTACT_JWT_MAX_TTL_SECS (default 7 days, floor 1 hour, off allowed) caps exp - now with OIDC's 60-second leeway.
  nbf is honoured. restactd token mint refuses a lifetime over the cap.
---
# ADR-0176 — HS256 tokens must expire, with a capped lifetime

**Status.** Accepted 2026-11-17, approved by Christopher Byrd on restactd#1513 · **Date:** 2026-11-17 · **Amends:** ADR-0017 · **Feature
token:** none · **Driven by:** restactd#1513 · **Relates to:** ADR-0026, ADR-0092, ADR-0109, ADR-0165 (D10 grammar),
restactd#1521, restactd#1517. No draft, `wit/`, x-restact schema or registry change.

## Context
ADR-0017's HS256 verifier rejected an expired token but accepted one with no `exp`, and set no limit on lifetime. One
leaked token therefore worked until the secret was rotated. OIDC already requires `exp`, `iss` and `aud`.

## Decisions
- **D1.** The verifier refuses a token with no `exp` (`401`, "token missing exp") for ordinary bearers, sub-tokens and
  delegated tokens, in the request chain, the budget class, the grant exchange and the CORS null-origin allowance.
  There is no off-switch.
- **D2.** `now == 0` refuses every token. `now >= exp` is expired, with no leeway.
- **D3.** `RESTACT_JWT_MAX_TTL_SECS` caps `exp - now`: a token is refused when it exceeds the cap + 60 s (OIDC's
  `LEEWAY_SECS`). The variable follows the ADR-0165 D10 grammar:
  - default 604800
  - `off` or `0` disables the cap
  - a whole number of at least 3600 is the cap
  - anything else refuses boot
  It is not an authentication variable, so it does not satisfy the unauthenticated-bind check. `off` with a secret
  logs a boot warning.
- **D4.** `nbf`, when present, must satisfy `now + 60 ≥ nbf`. `iat` is not read.
- **D5.** `restactd token mint` refuses a `--ttl` over `min(30d, cap)`, reading the variable the server reads.
  Sub-tokens (at most 900 s) and delegated tokens (at most `min(now + 900, grant expiry)`) are unchanged, and the
  1-hour floor keeps them valid.
- **D6.** Every refusal comes after the HMAC check, so it gives a forger no oracle.

## What this changes in ADR-0017
"Rejects expired tokens" becomes: rejects tokens without `exp`, expired, too long-lived (D3) or not yet valid (D4).

## Alternatives considered
- **Cap on `exp - iat`.** It needs `iat`, a second break for external minters, and `iat` is the issuer's claim, not
  the verifier's clock. Lost.
- **Exempt delegated tokens or clamp their `exp`.** Unneeded: their `exp` is already at most 900 s.
- **`token mint` clamps to the cap.** It would hand back a token shorter than the one asked for, without saying so.
  Lost to a refusal.
- **Advertise the cap in discovery.** That would be a schema change for a reference-host mechanism, and no client
  needs it.
- **A floor of 900 s.** It allows a tighter cap, but `token mint`'s 1-hour default would then be refused on such hosts.
- **Pass the cap through a process-global (`OnceLock`).** It needs less plumbing, but tests cannot vary it, and a new
  caller could silently skip it. Lost to an explicit parameter.
- **Also cap OIDC.** The IdP owns lifetime there. Out of scope.

## Consequences
External HS256 minters must emit `exp`, and anything over 7 days needs the variable set on the server. There are no
deployments, so there is no compatibility shim. In-crate router tests run with the cap off, and dedicated cells cover
it.

## Channel reach
- HTTP: a new `401` reason.
- `restact` and the `restact mcp` bridge: a forwarded bearer expires within the cap (partly mitigates #1521).
- `plugins/`: the auth-tokens skill and the configuration cheat-sheet.

## Residual risk
- A leaked token is still usable for up to the cap + 60 s.
- A stolen key (#1517) is unaffected.
- An over-cap token becomes valid once its remaining lifetime falls within the cap.
- Every node must set the same cap.
- OIDC remains uncapped.

## References
`host/src/auth.rs` (`verify_hs256`), `host/src/oidc.rs` (`verify_time`), `host/src/grants.rs` (`TOKEN_TTL_MAX_SECS`),
`host/src/sub_tokens.rs`, `host/src/cli/token.rs`, `docs/configuration.md`, RFC 7519 §4.1.4–4.1.6.

---
status: accepted
summary: >-
  `GET /act/<obj>?meta=policy&raw=1` returns the stored `$policy` (only explicitly set dimensions) instead of
  the effective, defaults-filled view, under the same owner-only gate. Ownership is fixed (ADR-0111).
---
# ADR-0034 — Raw `$policy` read (`?meta=policy&raw=1`)

See also [ADR-0200](0200-nested-anchor-policy-managed-by-anchor-above.md): a governed object's `$policy` is managed by the nearest marked anchor above it alone.

## Context

[ADR-0031] gave objects a baseline authorization policy (`$policy`, a client-writable reserved field
only the object's owner sets) and an owner-only read-back (`GET /act/<obj>?meta=policy`,
feature `object-policy-read`) returning the **effective** policy plus `$owner`. That view cannot
distinguish a dimension left unset (defaulted) from one an owner explicitly set to its default value:
an owner could not tell "I never set `write`" from "I set `write:[owner]` on purpose."

## Decision

**1. Ownership is fixed.** `$owner` is not client-writable: re-sending the current owner is a no-op, any
other `$owner` value is `403`, and only the operator's `POST /admin/reown` reassigns ownership
([ADR-0111](0111-ownership-is-fixed-admin-reown.md)).

**2. A raw policy view: `GET /act/<obj>?meta=policy&raw=1`** returns the **stored** `$policy` with
only the members it sets, instead of the effective (defaults-filled) policy. An unset list is left out,
never shown as an empty one, so the object's own owner can send the answer back as it is. Anyone else
who may set the `$policy` adds the lists that are missing (ADR-0031).
The gate (only the principal that may set `$policy` may read it, ADR-0031; under inheritance the
nearest marked anchor's owner, `anonymous` for an ownerless object) is identical for both views; `raw`
only changes the rendering. An object without a `$policy` answers `{}`: its
policy is the default or comes from above. One that does not parse is not rendered: the object is deny-all and both views answer `503`
([ADR-0062](0062-prefix-inherited-object-policy.md)).

## Rationale

`raw=1` reuses the existing read-back endpoint and gate; distinguishing set-versus-default is a
rendering choice, not a new authorization surface.

## Consequences

- `object_policy`, the `Executor` trait and `meta_op` carry a `raw` flag, threaded from the `?raw=`
  query parameter by the data-plane handler.

[ADR-0031]: 0031-object-policy-inheritance-accessors.md

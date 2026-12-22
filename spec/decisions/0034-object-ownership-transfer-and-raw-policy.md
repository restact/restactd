---
status: accepted
summary: >-
  `GET /v1/<obj>?meta=policy&raw=1` returns the stored `$policy` (only explicitly set dimensions) instead of
  the effective, defaults-filled view, under the same manage-authority gate. The ownership-transfer half of
  this ADR is withdrawn: ownership is fixed (ADR-0111).
---
# ADR-0034 — Raw `$policy` read (`?meta=policy&raw=1`)

Amended by [ADR-0200](0200-nested-anchor-policy-managed-by-anchor-above.md): a governed object's $policy is managed by the nearest marked anchor above it alone, so the "and, for an anchor that is itself governed, its own owner too" clause no longer holds.

## Context

[ADR-0031] gave objects a baseline authorization policy (`$policy`, a client-writable reserved field
gated by the object's `write` policy) and a manage-gated read-back (`GET /v1/<obj>?meta=policy`,
feature `object-policy-read`) returning the **effective** policy plus `$owner`. That view cannot
distinguish a dimension left unset (defaulted) from one an owner explicitly set to its default value:
a manager could not tell "I never set `write`" from "I set `write:[owner]` on purpose."

## Decision

**1. Ownership transfer — withdrawn.** This ADR originally made `$owner` client-writable so the
current owner could hand an object off. [ADR-0111](0111-ownership-is-fixed-admin-reown.md) withdrew
it: ownership is fixed, re-sending the current owner is a no-op, any other `$owner` value is `403`,
and only the operator's `POST /admin/reown` reassigns ownership.

**2. A raw policy view: `GET /v1/<obj>?meta=policy&raw=1`** returns the **stored** `$policy` — only
the dimensions explicitly set, unset ones empty — instead of the effective (defaults-filled) policy.
The manage-authority gate (the object's `write` policy) is identical for both views; `raw` only
changes the rendering. An absent or unparseable `$policy` yields an all-empty record (everything
defaulted).

## Rationale

`raw=1` reuses the existing read-back endpoint and gate; distinguishing set-versus-default is a
rendering choice, not a new authorization surface.

## Consequences

- `object_policy`, the `Executor` trait and `meta_op` carry a `raw` flag, threaded from the `?raw=`
  query parameter by the data-plane handler.

## Amendment (2026-11-11)

`$policy` is no longer gated by the object's `write` policy. Only the object's owner sets it (the
nearest marked anchor's owner (and, for an anchor that is itself governed, its own owner too) under inheritance, `anonymous` for an ownerless object), needing no
`write` grant, and `?meta=policy` (raw and effective) answers only that principal. The raw view
and the effective view share the one gate.

[ADR-0031]: 0031-object-policy-inheritance-accessors.md

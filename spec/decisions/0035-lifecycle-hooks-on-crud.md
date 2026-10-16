---
status: superseded
superseded-by: [39]
summary: >-
  Superseded by ADR-0039. Introduced lifecycle hooks (`onCreate`/`onChange`/`onDelete`) fired on data-plane
  PUT/DELETE as the mutating caller; ADR-0039 owns the current rule (registrant authority, firing on
  capability writes too, a `MAX_HOOK_DEPTH` recursion bound).
---
# ADR-0035 — Lifecycle hooks on the data plane (`onCreate`/`onChange`/`onDelete`)

This ADR introduced the lifecycle-hook slice of [ADR-0014](0014-events-triggers-scheduling.md): reserved
action verbs fired after a data-plane `PUT`/`DELETE`, running as the mutating caller, firing only on the
HTTP data plane. [ADR-0039](0039-lifecycle-hooks-and-events.md) replaced the authority model (hooks run
as their owner, the registrant) and the "data plane only, no recursion" rule (hooks also fire on
`object.set`/`set-at` writes, bounded by `MAX_HOOK_DEPTH`); read ADR-0039 for the current mechanism,
triggers, kind gate, ancestry resolution, kill switch (`RESTACT_LIFECYCLE_HOOKS`) and security notes.

---
status: accepted
amends: [39, 53, 83]
summary: >-
  A binary write is an object write. A data-plane binary PUT and a verb's set-bytes or set-bytes-at
  fire onCreate (nothing was stored) or onChange, publish the JSON write's lifecycle event with the
  same payload (no $blob-type or $blob-size), and reach subtree subscribers, once per object per
  commit as set and set-at do. No feature token, WIT or schema change.
---
# ADR-0157 — Binary writes fire hooks and events (restactd#1099)

Accepted 2026-11-10 by Chris Byrd, from the design for restactd#1099. He chose the behaviour on 2026-11-10
(stackumi/restact#55, option (a): no exception for binary values). Amends ADR-0039 (which writes fire
hooks and events), ADR-0053 (what a binary write does besides storing bytes) and ADR-0083 (subtree
deliveries include binary writes). The draft text is stackumi/restact#109 and #110, which need a
maintainer's approval like any change to the standard. The ADR that records `set-bytes` itself is
restactd#1279; this one covers only the reaction to a binary write. **No feature token and no `wit/`,
x-restact schema or discovery change.**

## Context

ADR-0039 says the lifecycle hooks and the auto-published lifecycle event fire on any object write. The
host makes an exception it never decided on. `object_put_blob_pending` (`host/src/wasm_exec/data.rs`)
commits the blob reference and provenance and returns `created` without calling `on_object_write`; its
comment says "no lifecycle event". The verb tier copies that silence: `persist_object_data`
(`host/src/wasm_exec.rs`) computes `blob_only` and records no change for a commit that wrote only the
`$blob*` reference, and `persist_atomic`'s phase C skips such an object with a comment pointing at this
issue.

So a binary write is invisible to hooks, to SSE subscribers on the object, to subtree subscribers
(ADR-0083's live-view invalidation), and to verb subscriptions. A page that shows an avatar never learns
it changed. A binary re-creation publishes no `onCreate`, so ADR-0143's incarnation boundary is missing
from the topic (restactd#1020 lists this case). And the same principal who cannot trigger a hook with
bytes can trigger it with `PUT {}`, so the silence protects nothing.

## Decisions

- **D1 — A binary write is an object write.** Every committed binary write runs the reaction a JSON
  write runs, through the same function, `on_object_write`. It publishes the lifecycle event on the
  object's topic, which feeds exact-topic SSE, subtree SSE and verb subscriptions, and then fires the
  hook. The event is `onCreate` when the object had no stored data before the write and `onChange`
  otherwise, using the `created` decision already made under the object's lock. The surfaces are:
  - the data-plane binary `PUT` and the embedding API's `object_put_blob_origin`, both through
    `object_put_blob_pending`, which calls `on_object_write` after the lock is released, at the same
    point `write_object_props_as` calls it for JSON;
  - a verb's bound `set-bytes`, which is staged and committed by `persist_object_data` or
    `persist_atomic`; the `blob_only` suppression in both is removed;
  - a verb's `set-bytes-at`: committed at once through `object_put_blob_pending` under `conditional`
    (so D1's first bullet covers it), or buffered and committed by `persist_atomic` under
    `atomic-invocation`.
- **D2 — The payload is unchanged.** The event and the hook input stay
  `{event, object, subject[, actor]}`, plus the host's `$publisher` on the event (ADR-0120). They carry
  no `$blob-type`, `$blob-size` or content hash. A client that wants the new type or size makes a
  conditional `GET` (`If-None-Match`), which costs one round trip. The reasons:
  - A JSON write and a binary write then look the same to every consumer, and a hook written for one
    works for the other.
  - The payload is not normative (ADR-0039, ADR-0083). Extra members would become a contract the draft
    does not define.
  - Retained events outlive changes to who may read the object (ADR-0158). An event that carries value
    metadata turns replay into a read of past values; the plain payload says only that the object
    changed.
  - The isolation parent's check on a republished, unmarked lifecycle event (name `onCreate` or
    `onChange`, data within `max_event_data_bytes` plus the topic length, at most `lifecycle_limit`
    per run, `host/src/process_exec.rs`) holds as it is, because the payload is the one it already
    admits.
- **D3 — One reaction per object per commit.** A binary write coalesces exactly as `set` and `set-at`
  do at the same consistency level:
  - `conditional`: the bound object's staged JSON properties and bytes commit together in
    `persist_object_data` and fire once. `created` is true only when nothing was stored before that
    commit. A `set-bytes-at` commits and fires at each call, as `set-at` does.
  - `atomic-invocation`: each changed object fires once after the whole write set commits (phase C),
    whatever mix of JSON and bytes it received.
  - A data-plane `PUT` fires once per request.
- **D4 — The hook read gate is unchanged.** The hook is skipped when its registrant cannot read the
  object (ADR-0120 D8, `object_directly_readable`). A binary write never changes `$policy` or `$owner`:
  it writes the `$blob*` reference and the provenance, and a creating write stamps `$owner` as a JSON
  creation does.
- **D5 — Delete and overwrite.**
  - A `DELETE` of a binary object is an ordinary `DELETE`: `publish_delete_boundary` records `onDelete`
    inside the critical section (ADR-0143 D2) and the hook fires after the lock is released. This is
    already the behaviour; a test now pins it.
  - An overwrite fires `onChange` even when the bytes are identical, since ADR-0039 fires on every
    successful write without comparing values. So do a JSON `PUT` onto a binary object and a binary
    `PUT` onto a JSON object.
  - There is no separate removal of a binary value. The `$blob*` names are reserved, so a `null` member
    or a verb's `remove` naming them is refused (ADR-0127) and fires nothing.
  - A binary write refused before it commits fires nothing. That covers `415`, `413`, `403`, `quota`,
    the governed-creation gate and a failed precondition.
- **D6 — No feature token; the existing switches apply.** The host now does what its advertised
  `lifecycle-hooks`, `event-subscriptions`, `verb-subscriptions`, `targeted-invalidation`,
  `binary-values` and `object-binary-write` tokens already promise. `RESTACT_LIFECYCLE_HOOKS=off` stops
  the hooks and `RESTACT_DISABLE_EVENTS` stops the events, for binary writes as for any other. There is
  no switch that restores the old silence: no deployment depends on it, and keeping one would preserve
  a nonconformance with ADR-0039.
- **D7 — Both backends and every store.** The reaction runs above the `Store` trait, so Mem, Fs and
  PostgreSQL behave alike. Under `RESTACT_ISOLATION=process`, the data-plane binary `PUT` runs in the
  parent (`ProcessExecutor` delegates `object_put_blob` to its inner executor), so its event and hook
  run there. A verb's `set-bytes` or `set-bytes-at` commits in the worker. The worker's bus captures the
  event, the parent republishes it with a real sequence number, and the hook runs in the worker with its
  fuel debited to the registrant, as for `set`.

## Threat model

- **A caller who controls a request** needs write authority on the object to make a binary write: the
  object's write policy, first writer owns, and the governed-creation gate. With that authority the
  same caller can already fire `onChange` with `PUT {}`. Binary writes add no trigger power. The
  request body never reaches the hook or the event, so a large body costs the hook's registrant nothing
  extra.
- **A verb author** cannot forge the event, because the lifecycle names are reserved to the host
  (ADR-0120 D1). A hook that writes bytes to the object it watches recurses only to `MAX_HOOK_DEPTH`;
  a binary write now counts in that chain as a JSON write does. Under `conditional`, a verb that calls
  `set-bytes-at` in a loop emits one event per call, exactly like `set-at`, bounded by its fuel and, in
  a worker, by `lifecycle_limit`.
- **A subscriber** learns that the object changed and who wrote it, which is what a JSON write already
  tells it. Delivery stays read-gated per event, and per descendant for subtree subscribers (ADR-0083),
  so nobody learns of a write to an object they cannot read. The payload holds no type, size or bytes.
- **Denial of wallet** is the ADR-0039 bound: the registrant's quota, the per-firing limits and
  `MAX_HOOK_DEPTH`. A writer can fire a registrant's hook at its own request rate, as with JSON.

## Alternatives considered

- **Spec exception: binary writes are silent** (stackumi/restact#55 option (b)). Rejected by the
  maintainer. Live views of media go stale, ADR-0143's boundary misses binary re-creations, and the
  draft would have two classes of writes.
- **Carry `$blob-type` and `$blob-size` in the payload.** Rejected for the reasons in D2.
- **A separate event or hook name for binary changes.** Rejected: it adds a reserved name (ADR-0120),
  makes clients subscribe to two names for one change, and breaks ADR-0039's three-hook model.
- **One event per `set-bytes` call.** Rejected: `set` coalesces per commit, and per-call events would
  let one commit emit many.
- **A feature token for the new behaviour.** Rejected: the host without it would not conform to
  ADR-0039, so there is nothing to opt into, and no deployment needs the old behaviour.

## Consequences

- A binary write now costs an event append (on PostgreSQL, one `event_log` row) and, where a hook is
  deployed, one hook run.
- A binary re-creation publishes `onCreate`, so ADR-0143's incarnation boundary holds for binary
  objects.
- Tests: `scripts/lifecycle-test.sh`, `scripts/binary-test.sh` and `scripts/schedule-test.sh` gain the
  binary cases on both backends; cargo unit tests cover both commits at both consistency levels; the
  conformance suite gains `OPT/HOOK-BINARY` and `OPT/EVENT-BINARY`.
- Docs: the lifecycle-hooks and object-data guides, the events section of `docs/http-api.md`, and the
  data-plane and schedules-events cheat-sheets say that binary writes fire hooks and events. The two
  code comments that say otherwise are rewritten.

## Channel reach

HTTP API: SSE subscribers, subtree subscribers and verb subscriptions now see binary writes. The
`restact mcp` bridge needs no code change; its `put_blob` tool now fires hooks and events as a binary
`PUT` does. `restact events tail` prints the events like any other. The `plugins/` cheat-sheets for the
data plane and for events are updated with the docs.

## Residual risk

- `on_object_write` publishes after the object's lock is released, so a binary write racing a delete
  of the same object can be published after that delete's `onDelete`. restactd#1020 owns this for
  every write; binary writes get its fix because they share the function.
- On PostgreSQL a failed event append drops the event (ADR-0050's best-effort rule), as it does for
  JSON writes.
- A hook that wants the type has to read the object, which costs the registrant's fuel.
- Under process isolation with `RESTACT_QUOTA_STORAGE_BYTES` set, a verb's `set-bytes` is still
  refused (restactd#227, part (b)); this ADR does not change that.

## References

restactd#1099, #1020, #1279, #227; stackumi/restact#55, #109, #110; ADR-0039, ADR-0053, ADR-0083,
ADR-0120, ADR-0127, ADR-0143, ADR-0151, ADR-0158.

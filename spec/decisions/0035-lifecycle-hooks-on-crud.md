# ADR-0035 — Lifecycle hooks on the data plane (`onCreate`/`onChange`/`onDelete`)

- Status: accepted; **authority model superseded by [ADR-0039]**
- Date: 2026-06-07

> **Superseded-in-part (C4).** This ADR specified hooks **run as the mutating caller**. [ADR-0039]
> changed that to **registrant authority**: a hook runs as its OWNER (the principal who deployed it),
> billed to the owner's tenant, with the owner's identity/object capabilities — not the writer's. That
> deliberately closes the confused-deputy exfiltration risk flagged in the Consequences below (a
> caller-authority hook could read the writer's ambient identity/data and exfiltrate them). The hook
> *mechanism*, triggers, reserved-action-name gate, synchronous best-effort firing, and bounds in this
> ADR remain in force; only the **authority/billing** model is replaced. Read this ADR with [ADR-0039]
> §Decision for the authoritative authority model.

## Context

[ADR-0014] fixed the model for server-initiated invocation — events, subscriptions, schedules, and
**lifecycle hooks** (reserved verb names beginning with `on`, invoked by the host on the affected
object, resolved up the inheritance chain exactly as accessor verbs mediate data access). It
deliberately reserved the *mechanism* and deferred the wire/registration shapes to a later phase; a
conformant server need not implement any of it.

The full events subsystem (a `publish` capability, topic objects, subscription/schedule resources,
SSE push) is a large surface. But the **lifecycle-hook slice** is small, self-contained, and
immediately useful: it needs no new capability and no new registration resource — a hook is just an
ordinary verb at a reserved name, and the trigger is a data-plane mutation that already runs
host-side. It is the MVP increment toward [ADR-0014] and unblocks the `profile-interaction`-style
"code runs when the object changes" pattern. The remaining events work (`publish`, subscriptions,
schedules, SSE) stays deferred in `DEFERRED.md`.

## Decision

**A data-plane mutation fires the bound object's lifecycle-hook verb, if one is deployed.** The three
reserved hook names and their triggers (feature `lifecycle-hooks`, ADR-0014's `on*` convention):

| HTTP on `/v1/<obj>` | Hook fired | When |
|---|---|---|
| `PUT` (object had no stored data) | `onCreate` | after the write commits |
| `PUT` (object already had data) | `onChange` | after the write commits |
| `DELETE` | `onDelete` | after the delete (and any coupled-mode cascade) commits |

- **Hooks are reserved actions.** `onCreate`/`onChange`/`onDelete` are side-effecting, so a deploy
  with `kind=function` is refused at upload (`400 invalid-input`, "must be an action") — mirroring the
  accessor kind gate ([ADR-0031]). A non-hook (application) verb name is unconstrained.
- **Resolution** is the ordinary registry walk: `<object_path>:<event>` resolves up the ancestry /
  `{id}` chain, so a hook deployed at `widget/{id}:onChange` fires for every `widget/<n>`. Inert until
  a hook actually resolves — no hook deployed → no behavior change.
- **Run as the mutating caller**, through the normal `Executor::invoke` path: the host frames a small
  JSON event payload `{"event","path","subject"}` as the verb input. Because invocation goes through
  the standard path, the hook is bound by the same fuel/epoch/memory limits, the per-tenant quota, and
  **its own execute policy** — so a hook author can gate *who* may trigger it, and the firing cannot
  exceed the caller's authority (the hook's `object` writes intersect the caller's, [ADR-0033]).
- **Synchronous + best-effort.** The hook runs inline, after the mutation has committed. A hook error
  or trap is logged to stderr and swallowed — the mutation is **kept**. A buggy or malicious hook can
  never brick a write (no fail-the-PUT amplification, no denial-of-write).
- **`onDelete` fires after the delete**, so it cannot read the now-gone data; it acts on `path` or on
  other objects. A hook bound *exactly* to a cascaded object ([ADR-0030]) won't resolve post-delete
  (it was removed); a `{id}`/ancestor hook survives and fires.
- **No recursion.** Hooks fire only on the **HTTP data plane** (`PUT`/`DELETE /v1/<obj>`). A hook's
  own object writes go through the `object` capability (`set`/`set-at`), not the data plane, so
  invoking a hook never dispatches further hooks — the fan-out is bounded at one level by
  construction, with no depth counter to tune.
- **Server-configurable.** On by default; `RESTACT_LIFECYCLE_HOOKS=off` disables firing entirely and
  drops the `lifecycle-hooks` feature + the `service.lifecycleHooks` flag from discovery. A deployed
  hook verb is then inert (still resolvable/invocable as a plain verb, just not auto-fired).

## Rationale

- Reuses verbs (handlers), the reserved-name convention (like accessors), runs-as-caller, limits, and
  quota — adding **zero** new primitives, exactly as [ADR-0014] framed hooks. The only new code is the
  "after a data-plane mutation, resolve-and-invoke `<obj>:<event>`" wiring.
- Best-effort + synchronous is the safe default for an untrusted-upload threat model: the mutation is
  the client's authoritative intent, and a hook (which may be malicious) must not be able to veto or
  amplify it. Charging the hook to the caller's quota + execute policy closes the denial-of-wallet and
  confused-deputy vectors that [ADR-0014] flagged for autonomous execution.
- Firing on the bare data plane only (not accessor-mediated CRUD or capability writes) makes the
  recursion bound structural rather than a tunable depth limit — the simplest thing that is provably
  safe.

## Consequences

- `host/src/data_plane.rs` gains `fire_lifecycle_hook`, called after a successful `object_put`
  (`onCreate` vs `onChange`) and `object_delete` (`onDelete`). The create-vs-change decision is made
  **under the per-object write lock**: `object_put`/`write_object_props` return a `was_created` bool
  (true iff the object had no stored data before this write — the same existence notion `GET /v1`
  uses, so a PUT to an object first written via the buffered `object.set`, which does not stamp
  `$owner`, is still an `onChange`), so the classification is atomic with the write and needs no
  separate pre-read — avoiding both a TOCTOU mis-classification under concurrent first PUTs and a
  redundant `get_attrs` on every write. `host/src/wasm_exec/types.rs` defines the
  `HOOK_ON_*` constants + `is_lifecycle_hook`;
  `wasm_exec/deploy.rs` extends `validate_accessor_kind` to force hooks to be actions; `discovery.rs`
  advertises the feature, the `service.lifecycleHooks` flag, and tags a hook verb `role:
  "lifecycle-hook"`. `app_state.rs`/`main.rs` thread the `RESTACT_LIFECYCLE_HOOKS` flag. The frozen WIT
  world and the `Executor` trait are unchanged.
- The OpenAPI extension adds `lifecycle-hooks` to `featureToken` and `lifecycle-hook` to the verb
  `role` enum (the `on[A-Z]…` name pattern was already reserved), and pins `kind: action` for the
  hook role to match the host's deploy gate.
- **Accessor dispatch shadows hooks.** Because hooks fire only in `data_plane_op` and accessor
  dispatch ([ADR-0031]) returns *before* it, a data-plane `PUT`/`DELETE` that is served by a deployed
  write-accessor (`:update`/`:create`/`:delete`) does **not** fire the object's `onChange`/`onCreate`/
  `onDelete` hook. This is the same early-return that gives the recursion bound (above); the
  consequence is that on an object with both a write-accessor and a hook, the hook silently won't fire
  for that method. An accessor that wants hook semantics should invoke the hook itself, or the
  deployment should pick one mechanism per method.
- New example `examples/lifecycle-hook/` (a hook that records each event on a separate `hooklog`
  object via `object.set-at`, so firing is observable over plain REST). Covered by `http_tests.rs`
  (`lifecycle_hooks_fire_on_create_change_and_delete`, `lifecycle_hook_must_be_an_action`,
  `lifecycle_hook_failure_keeps_the_mutation`, `lifecycle_hooks_disabled_does_not_fire_and_omits_feature`,
  `discovery_advertises_lifecycle_hook_role_and_feature`) and `scripts/lifecycle-test.sh` on **both**
  executor backends (in-process + process isolation).
- **Scope / deferred.** This is the lifecycle-hook slice of [ADR-0014] only. `onEnter`/`onPoke`-style
  interaction hooks, a `publish` capability, subscriptions, schedules, and SSE push remain deferred
  (`DEFERRED.md`). PUT-driven `onChange` fires on every successful PUT to an existing object even when
  no property value actually changed (the data plane does not diff); a value-diff "changed?" gate is a
  possible future refinement, not required for the MVP.
- **Alternatives considered, rejected:** (a) firing hooks on accessor-mediated CRUD and capability
  writes too — rejected for now because it reintroduces the recursion question (a hook that writes via
  the data plane could re-trigger) and needs a depth limit; the data-plane-only rule is provably
  bounded. (b) Asynchronous firing (queue the hook, return immediately) — deferred with the rest of
  the events subsystem; synchronous best-effort is simpler and gives the hook the caller's request
  context (principal) directly. (c) Failing the mutation when the hook fails — rejected: it hands a
  malicious or buggy hook a veto over writes.

## Security considerations

A lifecycle hook is **attacker-controlled code that the host auto-invokes** as a side effect of
another principal's write, so its threat surface deserves explicit treatment:

- **Run-as-caller is a confined deputy, not an escalation — but the hook author is a *different*
  principal than the caller.** The hook runs as the mutating caller, and all its `object` writes
  intersect that caller's authority ([ADR-0033]): a hook can never write where the caller couldn't, so
  there is **no write-privilege escalation**. The residual exposure is that the hook author's code
  executes *under the caller's identity* — it can read the caller's ambient identity ([ADR-0027]:
  `subject`/`roles`/`scopes`/`claim`) and write wherever the caller could. A malicious hook could thus
  exfiltrate a writer's identity/claims into an attacker-readable object (only one the caller can also
  write). This is the **same property accessor verbs already have** ([ADR-0031]: a `:get`/`:update`
  accessor also auto-runs as the caller on CRUD), and it bites only in the default **`implicit`**
  object-binding mode, where verbs and object data are deliberately independent planes ([ADR-0030]) and
  a non-owner may deploy a verb (including a `{id}`-rooted one) on any path. The mitigation already
  exists and is the standing recommendation for multi-tenant exposure: run a **coupled** binding mode
  (`auto-create`/`strict`), whose deploy gate refuses wildcard-rooted verbs and enforces
  verb-owner ⊆ object-owner (SEC-1), **and** enable authentication. A future hardening could extend
  that gate to auto-firing reserved-name verbs (hooks + accessors) even under `implicit`; that is a
  cross-cutting change tracked separately, not specific to this ADR.
- **Default execute policy is `public`** (like every verb). So a deployed hook auto-fires for *every*
  caller whose write it is bound to, until the owner narrows it (`execute: [owner]` restricts firing to
  the owner's own writes). "A hook author can gate who triggers it" is therefore opt-in; operators who
  want a hook to fire only for the owner must set it.
- **Denial-of-wallet.** Each fired hook is a *second* metered invocation on the write path, billed to
  the mutating caller's per-tenant quota and bounded by the verb's fuel/epoch/memory limits. But
  **quotas are off unless `RESTACT_QUOTA_FUEL`/`RESTACT_QUOTA_CALLS` are set** — so the denial-of-wallet
  "closure" is contingent on enabling them, which operators SHOULD do when hooks are enabled. Under
  **process isolation** (`RESTACT_ISOLATION=process`) each fire additionally spawns a worker
  subprocess, so a hot hooked object makes every write fork/exec/reap a process; the spawn cost is paid
  before fuel accounting. Treat hooks-under-isolation as a deliberate cost trade-off.
- **Capability ceiling.** Because a hook runs as the caller (not the author), it can only effect
  side-effects the *triggering caller* is already authorized for. Hooks are therefore suited to
  *amplifying the caller's own intent* (audit-as-the-actor, derived properties the actor could set),
  **not** to performing a privileged reaction the actor couldn't — that is the deferred
  attenuated-registrant model's ([ADR-0014]) territory.
- **A hook is also an ordinary, directly-invokable action.** `POST /v1/<obj>:onChange` invokes it
  directly (subject to its `execute` policy), independent of any mutation. The host-supplied event
  payload is **not** a trust signal: a hook MUST NOT treat the `event` field as proof a data-plane
  mutation actually occurred.
- **Best-effort swallowing can mask a mis-configured hook.** A hook whose `execute` policy denies the
  caller (or that traps) is logged to stderr and silently does not fire; the mutation proceeds. A
  too-restrictive policy thus yields *silent* non-firing — diagnosable from the stderr line, but with
  no client-visible signal.
- **`onDelete` under coupled modes.** A hook bound to the **exact** deleted path is removed by the
  cascade ([ADR-0030]) *before* `onDelete` would resolve, so it does not fire; under `implicit` (no
  cascade) an exactly-bound `onDelete` **does** fire. For portable behavior, bind lifecycle hooks at a
  `{id}`/ancestor pattern, not the exact concrete path.

[ADR-0014]: 0014-events-triggers-scheduling.md
[ADR-0027]: 0027-caller-identity-capability.md
[ADR-0030]: 0030-object-binding-modes.md
[ADR-0031]: 0031-object-policy-inheritance-accessors.md
[ADR-0033]: 0033-object-capability-shape-and-set-at.md

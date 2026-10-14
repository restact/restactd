---
slug: capability-confinement
name: 'Capability confinement: a verb never exceeds its caller'
type: concept
sources:
  - path: host/src/wasm_exec/data.rs
  - path: host/src/wasm_exec.rs
  - path: host/src/wasm_exec/types.rs
  - path: host/src/wasm_exec/props.rs
  - path: host/src/policy.rs
  - path: host/src/store.rs
  - path: host/src/auth.rs
  - path: wit/object.wit
  - path: spec/decisions/0003-untrusted-upload-trust-model.md
  - path: spec/decisions/0008-execution-identity-runs-as-caller.md
  - path: spec/decisions/0022-review-hardening-decisions.md
  - path: spec/decisions/0023-object-data-capability.md
  - path: spec/decisions/0044-runs-as-owner.md
  - path: spec/decisions/0046-atomic-invocation-consistency.md
  - path: scripts/spike-smoke.sh
  - path: scripts/auth-test.sh
links:
  - to: restact-execution-engine
    relation: relates
  - to: http-surface
    relation: relates
---

# Capability confinement: a verb never exceeds its caller

The threat model is **untrusted, possibly malicious uploads** (ADR-0003). A verb runs as its caller
(ADR-0008): effective authority is the caller's authority intersected with the verb's declared
capabilities and the object/verb policy. The one deliberate exception is `?runs_as=owner`
(ADR-0044), which switches to the owner's subject-only principal (`registrant_principal` in
`host/src/wasm_exec.rs`) only AFTER the execute check has passed against the real caller.

**C1 — the `object` capability never exceeds the caller.** The bound `get`/`set` and `get-at`
resolve through `ExecCtx::buffered_prop_read` / `buffered_prop_write_check` / `object_get_at` in
`host/src/wasm_exec/data.rs`. They apply the SAME whole-object `$policy` gate
(`object_read_allowed`, `object_policy_from_attrs` in `host/src/store.rs`) and resolve each
property's ACL registry-wide against the object's `$owner` — identical to the data plane's
`read_object` / `write_object_props`. The write-authorization core is factored once:
`check_object_write` / `check_object_size` (data.rs), shared verbatim by the data plane, the
buffered capability checks, and the ADR-0046 atomic commit (`persist_atomic` in wasm_exec.rs).
A change to authorization belongs in that shared core, never in one caller of it.

**C2 — function purity.** Each frame carries its verb kind; a `function` may not mutate observable
state: `object.set`/`set-at` and `event.publish` refuse with `403 forbidden-side-effect`, and
`compose.invoke` refuses a function→action edge. Deploy-time, `validate_function_call_edges`
(`wasm_exec/deploy.rs`) rejects a function whose declared call list names a deployed action, and
`call_allowed` (`wasm_exec/types.rs`) evaluates declared calls including `*:<verb>` patterns
(ADR-0043; actions only).

The subject-matcher vocabulary (`public`/`owner`/`sub:`/`role:`/`group:`/`scope:`/`claim:`,
plus the instance-only `prop:<name>`) lives in `host/src/policy.rs` and is shared by verb policy,
property ACLs and `$policy`. The black-box proof is unindexed shell: `scripts/spike-smoke.sh`
(the security spine) and `scripts/auth-test.sh`.

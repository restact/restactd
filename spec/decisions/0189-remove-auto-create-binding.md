---
status: proposed
amends: [30, 113, 118, 129]
summary: >-
  The auto-create object-binding mode is removed: RESTACT_OBJECT_BINDING takes implicit or strict. An explicit
  auto-create refuses to boot with a message naming strict; other unknown values keep ADR-0113's fallback.
  Discovery never advertises auto-create and the x-restact enum drops it. A client creates the object, then
  deploys. No feature token.
---
# ADR-0189 — Remove the `auto-create` object-binding mode (restactd#1836)

**Status.** Proposed 2026-12-01, pending two rulings by Nathan Byrd on restactd#1836: removal with no feature token
(a wire change), and D2's boot refusal; the code is built to both as flagged defaults. **Amends:** ADR-0030,
ADR-0113, ADR-0118 and ADR-0129 ([What no longer applies](#what-no-longer-applies)). **Feature token:** none.
**Driven by:** restactd#1836 and stackumi/restact#210.

**Standard change.** The Objects draft, the `object-binding` and `ancestor-creation-guard` rows of the
feature-token registry, `concepts.md` §2 and the x-restact schema's `objectBindingMode` enum change (D3). Each
needs a maintainer's approval; the draft and registry text is the change for stackumi/restact#210.

## Context

Under `auto-create` (ADR-0030), deploying a verb on an absent object also creates it, owned by the deployer. It is
the only deploy that writes an object, so each feature that touches object creation carries a branch for it: the
count check (ADR-0129), the discard when the deploy fails, the `onCreate` publish and hook actor (ADR-0156 D2,
ADR-0109 D9), the reserved delegation namespace (ADR-0109 D12), the ancestor guard (ADR-0118 D2), the `404` a
non-reader's upload gets where other coupled paths answer `409` (ADR-0023 A6), and log escaping (ADR-0100 D10).

Nothing uses the mode: stackumi runs `strict` or `implicit` and rejected `auto-create`, and restact-js never
implemented it. It is also the weaker coupled mode, since whoever deploys first at an absent path owns it where
`strict` refuses (ADR-0079). There is no release yet, so no operator depends on it.

## Decisions

### D1 — Two modes, `implicit` and `strict`

`ObjectBinding::AutoCreate` and `GateDecision::AutoCreate` go, with the upload path's materialization block, its
two verb-property arms, the executor seams only they called (`object_create_held`, `object_create_held_origin`,
`object_publish_created`, `object_discard_created`, `object_fire_created`), removed from the `Executor` trait and
both backends together, and the store-fault capture that existed only to report a failed materialization
(`capture_store_fault`, `FaultOutcome`, `CaptureGuard`). A deploy never writes an object; "coupled" in ADR-0030 and the records citing it means
`strict`; ADR-0113's default holds. A client that wants a verb on a new object creates it with a data-plane `PUT`,
which passes every creation gate, then deploys. The two are not atomic: a refused deploy leaves the object, owned
by the caller and counted against its quota.

### D2 — An explicit `auto-create` refuses to boot

`policy::removed_binding_value` recognizes `auto-create` (trimmed, like the other values). `serve` checks it
before it resolves the binding, logs the message as `fatal:` on the boot target and exits non-zero through the
ordinary boot refusal, before any listener binds:

```
fatal: RESTACT_OBJECT_BINDING=auto-create was removed; use strict (create the object, then deploy) or implicit
```

`restactd audit ancestry` (ADR-0118 D11, ADR-0124) makes the same check in `audit_guard_env` and refuses the
same way. Any other unrecognized value keeps ADR-0113 D2: `strict` on an authenticated host, `implicit`
otherwise, with a warning that now lists `implicit|strict`. Only the server reads the variable and a worker is
handed the resolved mode, so the two executor backends cannot disagree.

Why refuse: without authentication the fallback is `implicit`, which quietly uncouples a host whose operator
asked for coupling; with it, `strict` is safe but one-step deploys fail `409` with nothing at boot saying why.

### D3 — Discovery and the x-restact schema

`service.objectBinding` is never `auto-create`: `strict` with the `object-binding` token, or `implicit` without
it. restactd always names the mode; the Objects draft lets a server name `implicit` or omit the member, and a
document without it also means `implicit`. The token keeps its name and means `strict` is in force;
`ancestor-creation-guard` stays REQUIRED with authentication under `strict` or `object-policy-inheritance`; no
token is added. The x-restact `objectBindingMode` enum becomes `["implicit", "strict"]`; `make plugins-sync`
regenerates its two copies under `plugins/` and `python3 openapi/scripts/validate.py` stays green.

### D4 — Tests and suites

Written first, and run on both executor backends:

- `policy.rs` and `host/tests/adr0113_object_binding_default.rs`: an explicit `auto-create` exits non-zero by
  itself on an authenticated host and on an open one, with stderr naming `RESTACT_OBJECT_BINDING=auto-create` and
  `strict`; an unknown value keeps its fallback and its warning lists `implicit|strict`.
- Host tests that used the mode only for a coupled host run `strict` with a create step; tests of the
  materialization (discard, quota, hook, event, log line) and of `capture_store_fault` go with the code.
- `scripts/object-binding-test.sh` drops the `auto-create` column and the `auto_create_hidden_gate` and quota
  cells; `scripts/lifecycle-test.sh` creates its objects with two `PUT`s; `scripts/conformance-test.sh` runs
  its `objbind` leg as `strict` in-process and again under process isolation.
- Conformance: `OPT/OBJBIND-01` accepts only `strict`; `OPT/OBJBIND-TOKEN` treats only `strict` as coupled
  and fails a present `objectBinding` that is neither `implicit` nor `strict`, so an `auto-create` server
  fails with or without the token; `OPT/OBJBIND-GATE` loses its `auto-create` arm. Check ids stay.

No store changes: the materialization used the shared write core, so Mem, Fs and PostgreSQL lose the same caller.

## What no longer applies

- **ADR-0030.** The mode; the first-deploy exemption from ownership; the deferred materialization and "Verb-property
  updates do not auto-create"; the minting deploy's call-quota check; the Consequences clause; the 2026-10-22
  amendment's `404` for an upload (a non-reader's deploy gets `409`). Listing an empty object to its owner stays.
- **ADR-0113.** D2's honored values lose `auto-create`, which refuses boot.
- **ADR-0118.** The deploy as a creating edge (D1); D2's auto-create site and rollback; D4's rendering site; D6's
  bullet. "Coupled" in D2 and D5 reads `strict`.
- **ADR-0129.** The "auto-create at deploy" site, its D1 row and D4's deploy case; no deploy is refused `429`.

Text elsewhere loses its `auto-create` case with no change of rule: ADR-0023 A3 and A6, ADR-0079 residual 1,
ADR-0089, ADR-0100 D10, ADR-0109 D9 and D12, ADR-0138, ADR-0139 and ADR-0156 D2.

## Alternatives considered

- **Keep the mode, documented as discouraged.** Rejected: the costs in Context stay, for a mode with no known user
  that lets a deployer squat an absent path.
- **Deprecate it for one release, then remove it.** Rejected: there is no release yet, so it would serve nobody.
- **Treat `auto-create` like any unknown value.** Rejected: without authentication it resolves to `implicit`.
- **Map `auto-create` to `strict` with a warning.** Rejected: the operator learns of it from `409`s, not at boot.

## Consequences

- A one-step deploy onto an absent object is `409` on every coupled host. Seeds and clients create, then deploy.
- A host configured with `auto-create` does not boot until the variable changes. No such deployment is known.
  Objects such a host created are ordinary caller-owned objects; nothing in the store marks them.

## Threat model

An attacker who controls a request, a verb or an object value gains nothing: the change removes a write path and
adds no route, capability or answer. It removes the deploy-time squat of an absent path and one existence signal,
the `404` an upload got where a verb-property write got `409`. The create in the two-request flow goes through
the data plane's gates (authentication, governed creation, the ancestor guard, the object-count quota), and the
deploy still needs ownership and write authority. No WIT interface changes, so a verb gains nothing; C1 and C2 hold.

## Channel reach (consumer ADR-0052)

- **HTTP API.** Discovery and `/openapi.json`'s x-restact block never carry `auto-create`; no deploy creates an object.
- **`restact mcp` bridge and the `restact` CLI.** No change: they show the advertised mode and relay statuses.
- **`plugins/` skills.** The host-config and build-application skills and their references (config cheat-sheet,
  publish options, discovery, objects) drop the mode; `make plugins-sync`, then re-bless the lock after review.
- **Docs.** `docs/configuration.md`, the glossary, features, conformance, concepts and production pages,
  `conformance/README.md`, `CLAUDE.md` and the changelog.

## Residual risk

- A deploy refused after its create leaves an object the caller owns and pays quota for until it deletes it.
- A client written for one-step deploys gets `409` `object-binding`, with nothing earlier to warn it.

## References

ADR-0023, ADR-0030, ADR-0079, ADR-0089, ADR-0100, ADR-0109, ADR-0113, ADR-0118, ADR-0124, ADR-0129, ADR-0156.
restactd#1836; stackumi/restact#210.

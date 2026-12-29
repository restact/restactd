---
status: accepted
amends: [23]
summary: >-
  The WIT package rest-act:plugin@0.1.0 is frozen from the first restactd release without an -rc
  suffix, v0.1.0. Additions stay in 0.1.0 behind feature tokens, a breaking change needs a new
  package version, world.wit is not edited, and every change needs a maintainer's approval. Before
  that release a breaking change could keep the version and landed as one change set.
---
# ADR-0116 — The WIT package freezes at outside adoption

Decided 2026-10-17 (restactd #351).

Adoption: `v0.1.0`.
WIT digest: <the digest at the v0.1.0 tag>.

## Context

[ADR-0023](0023-object-data-capability.md) made `rest-act:plugin@0.1.0` frozen and additive growth
the rule. A freeze protects compiled components that other people hold. Before the first public
release, every component built against the package lives in this repository: the host bindings, the
Rust SDK, the runner components, and the examples.

The package grows by adding functions to existing interfaces as well as by adding files: `set-at-if`
([ADR-0061](0061-atomic-conditional-writes-and-cas.md)), `query`
([ADR-0071](0071-verb-object-query.md)) and `path` ([ADR-0080](0080-verb-self-path.md)) joined the
`object` interface. A freeze rule has to cover the whole package and say which changes are additive.

A change to the package is still expensive, because it ripples through every consumer listed above
and through the protocol draft. The rule below keeps changes rare and reviewed, before the freeze
and after it.

## Decision

### D1. Adoption starts the freeze

The package is every file under `wit/`. It is frozen from outside adoption, which starts at the first
public release of restactd: `v0.1.0`, the first tag with no `-rc` suffix. The lines under this ADR's
header record that release and the digest of the package at its tag.

### D2. Before adoption: discouraged, and approved one change at a time

Any change to a file under `wit/`, comments included, needs the maintainer's approval on the issue
or PR that makes it. An agent that needs one stops and escalates. Doc comments are part of the
parsed package and flow into generated bindings, so even a comment edit moves the vendored copy and
the committed bindings.

`scripts/check-wit-contract.sh` enforces the declaration part of this rule. It compares every
`wit/*.wit` file, with comments and blank lines stripped, against `wit/.contract-baseline`, and it
fails `make ci-static` and CI's `static` job on any difference (restactd #374). Re-blessing the
baseline is part of the change and needs the same approval.

A change is one of two kinds:

- **Additive.** A new function on an existing interface, or a new interface, world, or type in the
  package (in practice a sibling file next to `world.wit`). A component lists in its imports only the
  functions it was built against, and the host may provide more than a component asks for, so every
  existing component keeps linking. Each addition ships behind its own discovery feature token.
- **Breaking.** Any change to a declaration that already exists: renaming or removing it, changing a
  function's parameters or results, adding or removing a record field, a variant case, an enum case
  or a flag, or changing a world's imports or exports. Adding a case or a field changes the type, so
  it is breaking even though it looks like growth.

### D3. A breaking change lands as one coordinated change set

Before adoption a breaking change keeps the package version `0.1.0` and lands as one change set,
never in part. Main never holds a state where some consumers build against the old shape and some
against the new. The set covers:

1. `wit/` itself;
2. the host bindings (`bindgen!` and the linker functions in `host/src/wasm_exec.rs`);
3. the Rust SDK and its vendored copy under `sdk/rust/wit/` (`make check-sdk-wit`), and the
   script-visible surface in `sdk/bindings.json` with the JS and Python stubs
   (`make check-verb-types`) when that surface changes;
4. the three runner components, `examples/js-runner`, `examples/py-runner` and `examples/wasm-runner`, rebuilt;
5. every example and its committed bindings (`make check-bindings`);
6. the conformance suite;
7. the protocol draft and any registry row in restact-specs, through a restact-specs PR approved
   with this change and merged in step;
8. the plugin cheat-sheets (`make plugins-sync`, `make plugins-check`) and `docs/`.

After such a change, a stored component verb must be rebuilt and redeployed if it imports a
declaration the change touched; one that imports none of them keeps linking. A stored script verb
keeps the runner blob it was deployed with (`deploy_source_bound` in `host/src/wasm_exec/deploy.rs`
keeps it across a policy-only rewrite, and `verb_pre` in `host/src/wasm_exec.rs` links it at invoke time),
and both script runners are built against the superset world
`plugin-object-compose-event-llm-http-handler`, so in practice every stored
script verb must be redeployed to pick up the rebuilt runner. D4 says what happens to one that is
not.

### D4. What happens to a stored verb after a breaking change

The reference host's behaviour, covered by tests on both executor backends:

- **Upload.** A component is linked against the host's world at deploy, at a code replace and at
  runner registration. An import the host does not provide, or any link failure, is refused `403`
  `disallowed-import` naming the import; a component that links but lacks the verb world's export is
  refused `400` `invalid-component`. Nothing is stored when the check fails.
- **Boot.** Stored deployments are indexed from their records without compiling. Their import names
  are checked against the host's interface list, and each verb that names an interface the host no
  longer provides gets one `verb-unlinkable:` operator line. The verb stays listed in discovery.
- **Call.** A stored verb that no longer links answers `500` `verb-unlinkable`, naming the deployed
  route pattern and the import; no guest code runs. The failure is remembered per component hash,
  so later calls neither load nor link it again. ADR-0130 records the details, including how a
  process-isolation worker reports the failure to its parent.
- **Script verbs.** A script verb's record names the runner blob it was deployed with, so a stored
  JavaScript or Python verb keeps its old runner. After a breaking change that runner fails to link
  until the verb's source is redeployed; rebinding such verbs is restactd#517.

### D5. After adoption

- Additions stay in `rest-act:plugin@0.1.0`, each behind its own discovery feature token, under
  D2's definition of additive.
- A breaking change needs a new package version and a new feature token, as the draft requires.
  The ADR that makes the first one decides whether the host binds both versions at once.
- `wit/world.wit` is not edited at all, comments included. A comment edit in a sibling file still
  needs the maintainer's approval and leaves every declaration identical.

This amends ADR-0023 Sub-decision 1 ("`0.1.0` is frozen") to the scope above. Other ADRs that say
"`world.wit` byte-unchanged" describe the additions they made and stay as written.

## Alternatives considered

- **Freeze now as a contract** (no declaration changes, additions only). Rejected: it protects no one while every consumer is in this repository, and it blocks
  fixing a design mistake while the fix is still a bounded, reviewable change set.
- **Freeze now byte for byte** (ADR-0023's original rule). Rejected for the same reason, and it also
  blocks comment fixes such as the protocol rename.
- **Freeze when an outside party is known to depend on the package.** Rejected: once restactd is
  public, anyone may build against the package without telling us. That signal might never be
  observed, so the freeze would start late or never, after a break had already reached someone. The
  first public release is an event we control and can see.
- **No approval step before adoption.** Rejected: every change moves eight places at once, and the
  package is what the draft and the conformance suite describe. Requiring approval keeps changes
  rare and deliberate.
- **Bump the package version for every breaking change, even before adoption.** Rejected: import
  names carry the version (ADR-0023), so each bump rewrites every consumer's import strings and
  leaves the host binding two versions for nobody.

## Consequences

- A breaking change is possible before adoption, with approval, as one larger PR plus a
  restact-specs PR merged in step.
- Text that describes the WIT's stability (`CLAUDE.md`, the agent files, `wit/README.md`,
  `docs/reference/wit.md`) states D5's rule.
- A byte gate in `scripts/check-wit-contract.sh` locks `wit/world.wit` and its copies in `host/wit/`
  and `sdk/rust/wit/` against `scripts/wit-freeze.lock`.
- The draft's "MUST NOT make a breaking change under the same package version" binds from adoption.
  D3's exception covers only changes made before it.

## Channel reach

The rule itself changes nothing on the wire or in discovery. It reaches verb authors through the
SDK, the runners and the plugin cheat-sheets that describe the WIT's stability. The restact-mcp
bridge reads discovery, not the WIT, so only its authoring guides are affected, and only where they
call the WIT frozen. A breaking change made under D3 reaches every channel and states its own reach.

## Residual risk

1. The contract gate (D2) catches a declaration change, but a re-bless of `wit/.contract-baseline`
   is one command, and the gate cannot tell whether the maintainer approved it; review has to. The gate
   ignores comments. The byte gate covers only the three `world.wit` copies, and a reset or hand
   edit of its lock is caught only in review, as is a comment edit in any other file under `wit/`.
2. How a host serves two package versions after adoption is not designed.

## A release candidate does not trigger adoption (restactd#1795)

A public release candidate does not start the freeze. "The first public release" in D1 and in the
alternatives above means the first tag with no `-rc` suffix. Every
release's notes record the protocol revision, the package name, a digest of the `wit/*.wit` files,
the conformance version and whether the package is frozen (`docs/project/releasing.md`).

## References

- [ADR-0023](0023-object-data-capability.md), [ADR-0024](0024-js-scripting-embed-interpret.md),
  [ADR-0025](0025-python-scripting-tier-monty.md), [ADR-0061](0061-atomic-conditional-writes-and-cas.md),
  [ADR-0071](0071-verb-object-query.md), [ADR-0080](0080-verb-self-path.md),
  [ADR-0115](0115-restact-naming-restactd-spec-split-extensions.md)
- restactd #351, #374, #621, #625, #626, #627, #628
- restact-specs draft, §WIT contract
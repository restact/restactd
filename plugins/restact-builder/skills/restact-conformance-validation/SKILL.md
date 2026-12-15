---
name: restact-conformance-validation
description: Validate a REST:ACT implementation against the spec. Use when checking protocol compliance of a restact server, validating its /.well-known/restact discovery document against the x-restact schema, or running the black-box conformance suite (restact-conformance, RESTACT_BASE_URL). Covers the two-step ladder — a cheap live discovery-vs-schema check, then the full feature-gated conformance run — and how to read PASS/FAIL/WARN/SKIP results, including why an unadvertised optional feature is a SKIP (not a FAIL) under the small-core / advertised-optional-features model. For any server that speaks REST:ACT, not just the reference host.
---

# Validating a REST:ACT implementation

> If the restactd repo is checked out, prefer its canonical docs (`docs/`) — the references bundled here are self-contained distillations for when it is not.

Conformance is defined **black-box**: a runner drives any REST:ACT server over HTTP, reads its
`/.well-known/restact` discovery document to learn which optional features it advertises, and
asserts the mandatory core plus each advertised feature. It is the executable definition of
"compliant." Validate in two steps, cheapest first.

The target is a base URL and may carry a path (`https://h.example/restact`). The scripts append paths to
it as text, and the runner resolves `Location` and `service.openapi` against the request URL, so a prefix
survives. Never point either at the origin's root when the server has a prefix.

## Step 1 — discovery vs schema (cheap, seconds)

Before spinning up the full suite, check the server's discovery document is structurally valid
and its vocabulary is well-formed:

```sh
scripts/verify-discovery.sh <base-url>      # curl <base>/.well-known/restact | check_discovery.py
```

`verify-discovery.sh` pipes the live document into the vendored `references/check_discovery.py`,
validating it against `references/x-restact-extension.schema.json` (needs `python3` + `jsonschema`).
A failure here means the server isn't emitting a well-formed discovery document — fix that before
running the behavioral suite, which depends on parsing it. (These three files are provided
alongside this skill.)

## Step 2 — the full conformance suite

```sh
RESTACT_BASE_URL=http://127.0.0.1:8080 scripts/run-conformance.sh
```

`run-conformance.sh` locates the restactd repo (which carries the `restact-conformance` crate),
then runs `cargo run -p restact-conformance` against the target. Repo discovery: `$RESTACT_REPO`
if set → walk up from the cwd for `conformance/Cargo.toml` → offer a shallow `git clone` to a
cache dir (interactive; a non-interactive shell prints the clone command and exits). Needs a Rust
toolchain (`cargo`). See `references/running-conformance.md` for the full env-var table and
fixture setup.

## Reading the results

Each check has an id and a `<document> §<section>` label naming the draft section that defines it
(`CORE/METH-03`, `OPT/COMP-03`, `OPT/ASYNC-02`); `--profile core` runs only the core document's checks.
A check ends in one of four outcomes:

| Outcome | Meaning | Action |
|---|---|---|
| **PASS** | The assertion held. | none |
| **FAIL** | A MUST (or an advertised optional feature) was violated. | a real bug — fix it |
| **WARN** | A `SHOULD` was not met (e.g. a runaway loop not answered `429 cpu-budget`). | review; not a compliance failure |
| **SKIP** | An optional feature the server **does not advertise**, so it wasn't tested. | expected — not a gap |

The exit code is non-zero on any **FAIL**. WARN and SKIP do not fail the run.

For a script, `--format json` prints one `{"id","result","detail"}` object per line instead of the
table (`detail` is `null` on a PASS, unless the check adds a note: which of several allowed outcomes
the server gave, or a leg it did not run). The table has no colour codes off a terminal or with
`NO_COLOR` set.

## The advertised-features gating model — the key idea

REST:ACT is a **small mandatory core + advertised optional features**. The suite tests an
optional feature **only if the server advertises it** in `service.features`; an unadvertised
optional feature is **SKIPPED, not FAILED**. This is deliberate and load-bearing:

- A minimal-but-correct server that advertises only the core is fully conformant — a wall of SKIPs
  is a pass, not a shortfall.
- To *make* a feature get tested, the server must advertise it (and then it must actually work, or
  it FAILs). You cannot claim a feature in discovery and not implement it.
- So the honest way to expand coverage is to implement + advertise more features, not to silence
  SKIPs. Never treat a SKIP as something to "fix" by forcing the check on.

What is intrinsically **not** black-box testable and won't appear as a FAIL: MUSTs with no
observable (a `GET` MUST NOT mutate state; TLS transport), and features the reference host itself
doesn't advertise — the suite SKIPs those and will exercise them against a server that does
advertise them.

## Non-negotiable rules

- **Run step 1 before step 2.** A malformed discovery document makes the behavioral suite's
  feature-gating meaningless.
- **A SKIP is not a failure.** Read the summary as PASS/FAIL/WARN; SKIP is "not applicable here."
- **Tokens: setup vs authorization are separate.** On a host with auth on, fixture deploys need
  `RESTACT_CONFORMANCE_TOKEN` (a bearer — anonymous deploys are `401`). The owner/non-owner/
  anonymous `200`/`401`/`403` assertions additionally need a PAIR of distinct-subject tokens,
  `RESTACT_TOKEN_ALICE` + `RESTACT_TOKEN_BOB` — without them those checks SKIP.
- **The reference host runs it on both backends.** The restactd repo's conformance-test.sh wrapper
  runs the suite against the in-process AND process-isolation executors; a change must stay green on both.

## Related skills

- **restact-host-config-deploy** (this plugin) — the env vars that turn features on, so the suite
  tests them (a feature must be advertised to be checked).
- **restact-build-application** (this plugin) — `../restact-build-application/scripts/preflight.sh`
  there is the app-author's lightweight cousin of the discovery check (does the host advertise what
  *my app* needs).

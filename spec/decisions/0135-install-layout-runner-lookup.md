---
status: accepted
amends: [24, 25, 132]
summary: >-
  The host resolves its install layout once: an executable with a sibling share/restactd/ is
  installed and finds its runners there, anything else is a checkout with cwd-relative defaults.
  An explicit runner value that cannot be registered withdraws the tier. Release builds bake the
  runner hashes in through one channel, and the environment pin overrides the baked one.
---
# ADR-0135 — Install layout and script-runner lookup (restact#485, restact#516)

Accepted 2026-10-29. The release design rulings of 2026-10-20 (decisions 4 and 5: runner
hashes baked into release binaries, and no seeding from the working directory in an installed
binary) are made concrete here. Amends ADR-0024 and ADR-0025 (where the runner file is found, and
what "tier off" means) and ADR-0132 (what an installed layout seeds). Driven by restact#485
(a downloaded binary never found its runners) and restact#516 (a runner pin that failed open).
No feature token: discovery already omits a language whose runner is not registered.

## Context

A host that looks for both runners at fixed paths relative to its working directory finds them only in a
source checkout, so a downloaded binary starts with both script tiers off. And a pin that guards the
runner (`RESTACT_{JS,PY}_RUNNER_SHA`, the untrusted-code TCB) by only refusing to register the file fails
open: every node re-affirms the runner hash of each stored script verb, so the tier stays on for new
deploys with the older runner.

## Decisions

### D1. Two layouts, resolved once

`run()` resolves the layout before anything reads it and stores it for the life of the process.
`POST /admin/reset` and the bootstrap read the stored value. The resolution is:

1. Take `std::env::current_exe()` and canonicalize it, so a symlink such as
   `/usr/local/bin/restactd -> /opt/restactd/0.1.0/bin/restactd` finds `/opt/restactd/0.1.0/share`.
2. If the executable's parent directory has a sibling `share/restactd/` **directory**, the layout is
   **installed** with that share directory. A regular file at that path does not count, and neither
   does a share directory elsewhere (under the working directory, or beside the executable).
3. Otherwise, or when the executable cannot be resolved or canonicalized, the layout is a **checkout**
   and the working directory is recorded. A failure to resolve is logged as a boot warning with the
   reason.

Resolving once avoids reading `/proc/self/exe` after an in-place upgrade, when Linux reports the old
path with a ` (deleted)` suffix.

### D2. Lookup order

For each tier, `RESTACT_{JS,PY}_RUNNER_WASM` decides:

| Value | Installed | Checkout |
|---|---|---|
| unset, empty or blank | `<share>/runners/{js,py}_runner.wasm` | `examples/{js,py}-runner/target/wasm32-wasip2/release/{js,py}_runner.wasm` relative to the working directory |
| `off` (trimmed, any case) | tier off | tier off |
| any other value | that path only, no fallback | that path only, no fallback |

An installed binary never consults the working directory for a runner, even when the share directory
lacks one. Seeding has no layout default: with `RESTACT_SEED_DIRS` unset the host seeds nothing in either
layout ([ADR-0193](0193-startup-seeding.md) D1).

### D3. The effective pin

`effective pin = RESTACT_{JS,PY}_RUNNER_SHA when non-empty after trimming, else the baked release pin,
else none.` It applies to whichever file D2 chose, so a release binary never runs a runner it was not
built with unless the operator names both a path and its hash. The mismatch warning names the path,
both hashes and the pin's source (the variable, or "this release build"), and says which two variables
run a different runner. There is no escape value such as `RESTACT_JS_RUNNER_SHA=any`; an operator who
runs their own runner pins it.

### D4. Fail closed: what withdraws a tier

After the file is chosen, the tier's runner is registered or the tier is **withdrawn**: removed from
the executor's script runners, so discovery omits the language and a new deploy or redeploy answers
`415`. A tier is withdrawn when:

- the value is `off`;
- an explicit value cannot be registered: the file is missing or unreadable, or it is not a valid
  component, or its hash fails the pin;
- a pin is in force and the file fails it or is absent at the default path.

A default path whose file is absent or cannot be registered, with no pin, is the one case that keeps
the runner an earlier boot stored (a source build whose runner file has gone or is broken). Already-deployed script verbs are never touched:
each keeps the runner hash it was deployed with (ADR-0024's deploy-time binding), on both executor
backends, and the process-isolation workers, which never bootstrap, execute them as before. Turning a
tier off stops new code and does not break running applications. Rebinding or stopping such verbs is
restact#517.

### D5. Boot lines

Parent only, on stdout, each on the print allowlist:

```text
layout: installed (share /usr/local/share/restactd)
layout: checkout (cwd /home/u/restactd)
javascript: /usr/local/share/restactd/runners/js_runner.wasm sha256 6c1e0f3a9b2d… (pin: this release build)
javascript: /path/js_runner.wasm sha256 6c1e0f3a9b2d…
javascript: off (<reason>)
javascript: stored runner kept (<reason>)
```

The `(pin: …)` suffix appears when a pin is in force. The last two lines are the two forms for a tier
whose runner was not registered from a file at this boot. The line is derived from the executor's real
state after the withdrawal step: `off (<reason>)` is printed only when the language is really gone, and
`stored runner kept (<reason>)` when a runner re-affirmed from a stored verb still serves it. The reason
is the variable set to `off`, the unreadable or missing path, a pin mismatch with its source, or a
registration failure. Printing `off` for any unregistered tier would
misreport the stored-runner case.

### D6. The baked hash is one channel

`host/build.rs` reads `RESTACT_BUILD_{JS,PY}_RUNNER_SHA` (64 lowercase hex, both or neither, else the
build fails) and **always** emits `RESTACT_BAKED_{JS,PY}_RUNNER_SHA`, empty when the build is not
stamped, which also overrides any ambient `RESTACT_BAKED_*` in the build environment. `baked_runner_sha`
reads those two values, and the `js-runner=` / `py-runner=` tokens of the `--version` line are built from
the same values, so the pin the lookup enforces and the hash the version line prints cannot differ. A
test pins that equality. Source builds, `cargo install` and the dev image carry no baked pin.

### D7. A required tier refuses the boot

`RESTACT_REQUIRE_SCRIPT_TIERS` (`js`, `python`) and `HostBuilder::require_script_tier` name tiers the server must
not start without, and the server requires what either names. When the runner of such a tier is not registered from a
file at this boot, the server exits with status 1 and the reason, after both runners were tried and before any seed is
written. A runner kept from the store does not count: whoever requires a tier wants the runner this installation
names, not one an earlier boot left. A tier nobody requires starts off with a warning or a boot line, as D4 and D5 say.

The check runs only at boot. `POST /admin/reset` runs on a server that is already serving, so there a runner that
fails stays a warning.

## Alternatives considered

- **A `RESTACT_SHARE_DIR` variable instead of detection.** Explicit, but every installed user would set
  it, and an unset one silently reverts to the cwd lookup this ADR removes.
- **Fall back to the working directory when the share directory lacks a runner.** Keeps a half-installed
  tree working, and lets any directory the process starts in supply the TCB. Rejected.
- **An `any` escape for the baked pin.** One more way to run an unreviewed runner. An operator pins their
  own runner instead.
- **A stored runner stands in for a withdrawn one.** It makes the pin meaningless. Rejected for any explicit value or
  pin.

## Consequences

- A downloaded binary serves both script tiers with no configuration, from any working directory.
- A swapped `share/` runner in a release build leaves the tier off rather than running it.
- Behaviour on PostgreSQL matches the filesystem store: the withdrawal and the stored-verb survival
  are properties of the executor, not of the backend.
- An operator who names a runner path must also name its hash on a release build.

## Channel reach

Discovery (`acceptedSourceLanguages`), `PUT`/`POST` deploy (`415`) and the boot lines are the surfaces
that change. The `restact` CLI and the `restact mcp` bridge read discovery, so they follow it with no
change. Conformance gates on discovery and is unaffected.

## Residual risk

- **The share directory is trusted, with no ownership or permission check.** A source build, which has
  no baked pin, run from a location a local user can write (a world-writable prefix) lets that user
  plant `share/restactd/runners/*.wasm`. A release build fails closed through the baked pin. An
  operator who runs an unstamped binary from a shared location sets `RESTACT_{JS,PY}_RUNNER_SHA`.
- **A deleted executable falls back to a checkout.** If the file behind `current_exe` is gone at start
  (replaced during an upgrade race), canonicalization fails and the layout is a checkout, so the
  cwd-relative defaults apply. The fallback is logged with its reason.
- **Verbs deployed before a withdrawal keep their runner** until restact#517 rebinds them.

## References

- Design: `release.md` sections 5.1 to 5.5 and decisions 4 and 5 of 16 (2026-10-20).
- [ADR-0024](0024-js-scripting-embed-interpret.md), [ADR-0025](0025-python-scripting-tier-monty.md),
  [ADR-0132](0132-example-content-opt-in.md).
- `host/src/install_layout.rs`, `host/src/runner_pin.rs`, `host/src/bootstrap.rs` (`bootstrap_tier`),
  `host/build.rs`; tests `host/tests/install_layout_boot.rs`, `host/tests/build_runner_pins_t3.rs`.

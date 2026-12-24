# Contributing

restactd welcomes bug reports, fixes, new examples and documentation changes. This page covers how to propose a change and what a change has to satisfy before it merges.

## Report a problem or propose a change

Open an issue at [github.com/restact/restactd/issues](https://github.com/restact/restactd/issues). A bug report is most useful with the request you sent, the response you got, the response you expected, and the `GET /.well-known/restact` document of the host. For a larger change, open an issue first and describe the problem before the solution, so the design can be agreed before you write code.

Report a security problem privately, not in a public issue. See [`SECURITY.md`](../../SECURITY.md).

## Set up

[Development setup](../development.md) lists the toolchain, the `make` targets and the test suites. The short version:

```sh
git clone https://github.com/<you>/restactd   # your fork
cd restactd
git remote add upstream https://github.com/restact/restactd
./scripts/bootstrap.sh     # Rust toolchain, wasm target, cargo-component and friends
make build-all             # host, example verbs, and both scripting-tier runners
make run                   # serves http://127.0.0.1:8080
```

`./scripts/bootstrap.sh` also installs or checks the tools `make ci` and your first commit need (gitleaks, cargo-deny, cargo-nextest, shellcheck, node, actionlint, zizmor, PyYAML, jsonschema). Without gitleaks, the first `git commit` fails in the secret-scan hook that bootstrap enables.

Rust is pinned to an exact version in `mise.toml`, `rust-toolchain.toml`, the workspace `rust-version` and the `rust:` tag and digest of the Dockerfile's builder and runners stages. `make check-toolchain-pin` fails if they disagree. A change to `Cargo.lock`, `deny.toml` or that pin can also need `make notices`; see [Third-party notices](releasing.md#third-party-notices).

## Formatting

Rust is formatted with rustfmt: run `make fmt` (it covers the workspace, `sdk/rust` and each crate under `examples/`), or run `make fmt-check` to see what would change. CI runs that check and fails a pull request that is not formatted. To have `git blame` skip the one commit that formatted the tree, run `git config blame.ignoreRevsFile .git-blame-ignore-revs`. `.editorconfig` records the indentation for the other languages. Clippy with warnings as errors is the lint gate.

## Branch and pull request

1. Fork the repository and do your work on a branch of your fork, not on its `main`.
2. Keep a pull request to one concern. A change to behavior comes with its tests and its documentation in the same pull request.
3. In the description, name the issue the change touches: `Closes #N` for a full fix, `Part of #N` for a partial one.
4. CI runs on the pull request. A change that touches only Markdown pages directly in `docs/` (including `docs/README.md`), any file under a `docs/` subdirectory other than `docs/guides/rust.md` (which `make check-rust-snippets` compiles), `docs-site/`, most design records in `spec/decisions/`, or top-level Markdown and licence files skips the heavy jobs, when the pull request targets `main` (a pull request into any other branch runs them all). A change to Markdown elsewhere in the tree (for example under `cli/`), to a non-Markdown file directly in `docs/`, or to a file such as `Makefile` or `Cargo.toml`, still runs them.

## Licence and sign-off

restactd is licensed under the [Apache License, Version 2.0](https://github.com/restact/restactd/blob/main/LICENSE), and a contribution is licensed under the same terms (section 5 of the licence). Every commit must carry a `Signed-off-by:` line with your name and email, certifying the [Developer Certificate of Origin 1.1](https://developercertificate.org/): that you wrote the change, or otherwise have the right to submit it under the project's licence. `git commit -s` adds the line; `git rebase --signoff $(git merge-base HEAD upstream/main)` adds it to the commits already on your branch, where `upstream` is this repository. A check on each pull request verifies that every commit, merge commits aside, carries a `Signed-off-by:` line matching its author's name and email; Dependabot's own sign-off is accepted. The check is not required to merge. If it fails, run the rebase command above and force-push. Set `user.name` and `user.email` to the identity the commits are authored with, so the sign-off matches.

## Tests are the source of truth

When you change observable behavior, extend the tests in the same change:

- `./scripts/spike-smoke.sh` is the fast black-box suite for the security spine (invocation, limits, routing, upload allow-list, composition, auth).
- `./scripts/conformance-test.sh` runs the [conformance suite](../reference/conformance.md).
- The other `scripts/*-test.sh` suites cover one area each: auth, persistence, quotas, isolation, lifecycle hooks, schedules, egress and more. [Development setup](../development.md#test) lists them.

Both the smoke suite and the conformance suite must pass on both executor backends, the in-process executor and the process-isolation worker. `make ci` runs most of the gates CI runs (about 9 to 17 minutes on an unchanged tree with a warm build directory, about 25 after a change to the host crate, and about 30 from a cold build directory; see [Development setup](../development.md#how-long-make-ci-takes)): clippy with warnings as errors, unit tests, dependency checks, the secrets scan and the lint for the agent plugins. It leaves out the black-box suites (`make suites`, the plugin end-to-end suite included) and the otel and PostgreSQL jobs (`make ci-otel`, `make postgres-test`).

## Rules that protect compatibility

- The WIT package `rest-act:plugin@0.1.0` is not frozen until outside adoption (the first release that is not a release candidate, or earlier if a maintainer declares it), but a change to anything under `wit/` needs a maintainer's approval first. Add a capability as a new interface or world in the same package, so compiled verbs keep linking. A change to an existing declaration touches every component built against the package and lands as one change set. After the freeze, existing declarations are never edited. See [WIT interfaces](../reference/wit.md#stability).
- Every optional feature is advertised in discovery and works only when advertised. A new feature gets its own token, and the host answers `501` for a verb that requires an unsupported feature. See [Feature flags in discovery](../reference/features.md).
- The `x-restact` JSON Schema in `openapi/x-restact-extension.schema.json` is strict. Extend it with a new `$defs` entry, then run `python3 openapi/scripts/validate.py`.
- In the process-isolation worker, only the response goes to stdout. Write diagnostics with `eprintln!`.
- The protocol itself lives in the [Specification repository](https://github.com/restact/restact). A change to the wire format, to a registry, or to the meaning of a feature token is a pull request there, and it needs agreement before the implementation follows.

## Comments

A comment says why the code can't show, in as few lines as it takes, usually one or two. When an ADR holds the reasoning, link it instead of retelling it.

- No history. Leave out "previously", "no longer", "before this change" and the like; the comment describes the code as it is, and git has the rest.
- No internal labels. Stage, tranche, round and review-finding tags (`C.7a`, `fix round 1`, `SEC-H1`) mean nothing to the next reader.
- Keep the reason a security check exists, shortened to a line. Never delete it.
- A manifest gets one comment line per dependency, and only when the dependency's presence or pin needs explaining.
- Items that are part of a public API carry documentation comments that follow the same rules.

## Secrets

A pre-commit hook runs [gitleaks](https://github.com/gitleaks/gitleaks) over staged changes. Enable it once per clone with `make bootstrap` or `git config core.hooksPath .githooks`. CI also scans the full history (`make secrets-scan`). If the hook flags a real secret, unstage it and rotate it. If it flags a false positive, mark the line with `gitleaks:allow` and say why in the pull request.

## Design decisions

Non-obvious design decisions are recorded as numbered Architecture Decision Records in the `spec/decisions/` directory, with an index in its README. A maintainer writes the record when a change needs one, so you do not need to draft an ADR with your pull request; the reviewer will say if one is needed. `make adr-check` validates the format of the records in the tree.

## Documentation

These pages live under [`docs/`](https://github.com/restact/restactd/tree/main/docs) and are plain Markdown, readable on GitHub. If you change the HTTP surface, update [HTTP API](../http-api.md) and, for configuration, [Configuration](../configuration.md). The agent skills under `plugins/` carry cheat-sheets distilled from these pages; `make plugins-check` tells you when one needs a review. A change to a page listed in `plugins/tools/distilled-sources.map` must edit one of its cheat-sheets or carry a `Plugins-Reviewed: <what you checked>` trailer on one of its commits, and this holds for every contributor.

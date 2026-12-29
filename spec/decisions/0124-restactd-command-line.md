---
status: accepted
amends: [118]
summary: >-
  restactd reads server settings only from RESTACT_* variables; argv carries one-shot commands
  (healthcheck, token mint, audit ancestry, reown, identity-key, subject, and ADR-0125's checkpoint and restore). --version
  prints one build line, which is never served over HTTP. healthcheck replaces curl in the images,
  and token mint signs an HS256 token with the server's own secret.
---
# ADR-0124 — The restactd command line (restact#478, restact#505)

Proposed 2026-10-21, from the command-line design of 2026-10-20. Accepted 2026-10-27.
Driven by restact#478, restact#505 and restact#392.
[ADR-0125](0125-data-directory-lock-checkpoint-restore.md) holds the `checkpoint` and `restore`
commands and the data-directory lock they rely on. Amends ADR-0118 D11 (the ancestry audit is a
command, not an env mode; D1). No feature token, no discovery change, and nothing here is reachable
over HTTP.

## Context

Every restactd setting is a `RESTACT_*` environment variable (`docs/configuration.md`). Some
operator tasks want a one-shot command instead: a container health probe (the images install curl
only for `HEALTHCHECK`), an HS256 token signed with the server's secret without copying that secret
out of the server's environment, the read-only ancestry audit of ADR-0118 D11, and ADR-0125's
checkpoint and restore. Operators and bug reports also need to say which build is running: its
commit, its cargo features, and whether it is a release.

## Decisions

### D1. Settings come from the environment; argv carries one-shot commands

Server configuration stays env-only. argv never carries a server setting: there is no `--bind` and
no `--data-dir`. The process-isolation worker is re-executed with the parent's environment, minus
the variables the parent scrubs for it (`process_exec.rs`), and no arguments, so a setting on argv
would not reach it. Containers and Kubernetes configure through the environment already, and one
source keeps a later `restactd config check` (restact#506) simple.

argv carries commands and each command's own parameters. A command may read the `RESTACT_*`
variables the server reads, through the same parsing functions, never a second copy. It reads only
host variables, never a client one such as `RESTACT_TOKEN`.

| Invocation | Result |
|---|---|
| `restactd` | Serves. |
| `restactd --version`, `-V` | The version line (D2) on stdout, exit 0. |
| `restactd --help`, `-h` | Help on stdout, exit 0. |
| `restactd healthcheck`, `restactd token mint` | D4. |
| `restactd checkpoint`, `restactd restore` | ADR-0125 D2 and D3. |
| `restactd audit ancestry` | ADR-0118 D11, below. |
| `restactd reown` | [ADR-0131](0131-offline-reown.md). |
| `restactd identity-key create`, `identity-key mode` | [ADR-0173](0173-pairwise-caller-identity.md). |
| `restactd subject refuse`, `subject allow`, `subject list` | [ADR-0225](0225-an-operator-can-refuse-a-subject.md). |
| Anything else | A usage error on stderr, nothing on stdout, exit 2. |

`--help` and `--version` read no `RESTACT_*` variable, start no telemetry, open no store and bind
nothing. No command starts a server. Later commands follow the same rules: `config check`
(restact#506) and `migrate` (restact#507).

The parser is clap 4 with derive and without its `color` and `wrap_help` features (`std`, `derive`,
`help`, `usage`, `error-context`, `suggestions`). clap never prints or exits by itself: `cli::main`
calls `try_parse_from` and prints the rendered help, version or usage error at its own `print!` and
`eprint!` sites, so the ADR-0100 print allowlist sees every one. A command writes only its result to
stdout and its diagnostics to stderr, and each new print site joins the allowlist.

The ancestry audit (amends ADR-0118 D11) is `restactd audit ancestry`. Its
semantics are D11's: it starts no listener, prints `ancestry-audit:` lines, and exits 0 with no
findings, 3 with findings and 1 when it cannot complete; a usage error is 2. A serving host's
one-line hint names the command.

The audit never creates or stamps a store. Before it opens a filesystem store it checks
`RESTACT_DATA_DIR`, and each refusal is one stderr line naming the directory:

- A directory that holds `RESTORE-IN-PROGRESS.json`, checked first, is exit 1, since the audit
  cannot complete on a half-restored store. A server refuses it too (ADR-0125 D1), and the line
  names the `restactd restore` command that finishes the restore.
- A directory that is not a store root (missing, empty, or without a `format.json` naming a format
  this binary reads) is exit 2, a configuration error.

It then opens the store through `build_audit_executor` (`pg::connect_audit`, which runs no migrations,
or `FsStore::open_for_inspection`, which leaves an unfinished reset as it finds it), not through
`open_backends`, which migrates and takes the lock. It takes no data-directory lock (ADR-0125 D1), because it
writes no store data and is meant to run beside a live server.

Embedders keep calling `restactd::run(builder)`. The commands belong to the stock binary's
`cli::main`, which serves with the stock extension set, so an embedder's own binary has none of
them. An entry point that takes the embedder's builder (`cli::main_with`) waits until a command
needs the builder.

argv, stdin and the environment come from whoever starts the process: an operator shell,
`docker run`, a Kubernetes spec. No uploaded verb, object value or HTTP request reaches any of
them, so the parser and the commands sit outside the upload threat model. The parse runs before any
secret is read.

### D2. The version line

```
restactd <version> commit=<commit> target=<triple> profile=<profile> features=<features>
```

- `<version>` is `dev` for a source build and the release version for a release build. A build
  with `RESTACT_RELEASE_VERSION` set (empty counts as unset) is a release build. The value must be
  `MAJOR.MINOR.PATCH` with an optional `-prerelease`, no leading `v`, no `+build` and no leading
  zeros, and must equal the crate version, or the build fails naming both values. A tag therefore
  cannot ship a binary that reports another version (the build-time half of restact#523).
- A packaged crate, one with the `.cargo_vcs_info.json` that only `cargo package` writes, is a
  release build too and reports the crate version, since a crate is published only from a release
  tag. The crate version must have the same shape as a release value, and a `RESTACT_RELEASE_VERSION`
  that is set still has to equal it. `host/build/buildinfo.rs` decides this for `restactd`;
  `restact` builds a byte-identical copy, `cli/build/buildinfo.rs`, which
  `make check-cli-buildinfo` keeps in sync.
- Every other build prints `dev`. Between releases the crate version stays at the last release, so
  `dev` with a commit says more than a stale number would.
- `<commit>` is 7 to 12 lowercase hex digits, optionally followed by `-dirty`, or the literal
  `unknown`. git and packaging data give 12 digits; a shorter `RESTACT_BUILD_COMMIT` keeps its own
  length (D3).
- `<triple>` is the compile target. `<profile>` is `release` or `debug`, from cargo's `PROFILE`, so
  a custom profile that inherits from `release` prints `release`.
- `<features>` lists the enabled cargo features of `restactd`, sorted and comma-joined, with
  `default` left out, or `none`.
- A release build that carries baked-in runner hashes appends `js-runner=<64 hex>` and
  `py-runner=<64 hex>`, both or neither.

The line has no build timestamp, commit date or rustc version: the commit dates the build and the
toolchain is pinned.

`--version` and the boot line print the same constant. A serving host prints it as its first
stdout line, a plain ADR-0100 D3 banner, after the `RESTACT_WORKER` branch has returned, so a worker
never prints it. It is never appended to the `REST:ACT host on http://...` banner, which tests and
scripts parse.

The build information is never served over HTTP: no discovery field, no response header, no
`/version` route. A boot event and OpenTelemetry `service.version` are local channels, tracked in
restact#515.

### D3. Build-time capture

`host/build.rs` computes the line, with its pure logic in `host/build/buildinfo.rs`, which the
tests include by path. Both ship in the crate tarball, and there are no build-dependencies.

The commit comes from the first of these that answers:

1. `RESTACT_BUILD_COMMIT`: 7 to 40 lowercase hex digits, optionally followed by `-dirty`, cut to
   its first 12 digits when longer. Any other non-empty value fails the build, because a bad value
   is a packaging bug and should not ship as `unknown`.
2. `.cargo_vcs_info.json` in the package directory, for crates.io installs.
3. git, in every profile, only when `git rev-parse --show-toplevel` from the package directory
   names its parent (both canonicalized), so a vendored copy inside another repository never
   reports that repository's commit. Dirty means `git status --porcelain --untracked-files=no`
   prints something. Every git call runs with `GIT_OPTIONAL_LOCKS=0`, so the build never takes
   git's optional index lock. The script reruns when `HEAD` or the ref it names moves, never on
   `.git/index`, and no git failure fails the build.
4. `unknown`.

Build-time variables start with `RESTACT_`: `RESTACT_BUILD_COMMIT`,
`RESTACT_RELEASE_VERSION`, and the runner pins `RESTACT_BUILD_JS_RUNNER_SHA` and
`RESTACT_BUILD_PY_RUNNER_SHA` (64 lowercase hex each, both or neither, else the build fails). `docs/configuration.md`
lists them under "Build-time variables", and the server never
reads them.

The Docker build context has no `.git` (`.dockerignore`), so the `Dockerfile` takes
`RESTACT_BUILD_COMMIT` and `RESTACT_RELEASE_VERSION` as build arguments, declared just before the
`restactd` compile so the shared layers above it stay cached. `make docker-build` passes the commit.
Image CI passes the version on tag builds and fails when `--version` reports `commit=unknown` or a
version other than the tag's.

Reading git in every profile means each commit or checkout recompiles the `restactd` package. That
is the price of a source build that names its commit; a fixed `RESTACT_BUILD_COMMIT` turns the git
path off. The script runs git only inside the repository being compiled, whose source already runs
code at build time, so git configuration there grants nothing new.

### D4. healthcheck and token mint

`restactd healthcheck [--ready] [--timeout D]` probes the running host, replacing curl in the
images.

- It resolves the host and port in `RESTACT_PROBE_BIND` when set, else `RESTACT_BIND` (default `127.0.0.1:8080`) with
  `ToSocketAddrs`,
  as the server's bind does. An IP literal is probed as given, and a name such as `localhost` gives
  the resolver's addresses in the resolver's order. An unspecified address maps to its loopback:
  `0.0.0.0` to `127.0.0.1`, `[::]` to `[::1]`. Port 0, or a host that does not resolve, is exit 2.
  There is no `--url`.
- It tries the addresses in order and moves to the next after any failed connection (refused,
  unreachable, an address family the machine lacks). The first address that accepts a connection
  decides the result. The timeout, 3 seconds by default, bounds the whole probe, not each address.
- It sends `GET /healthz`, or `GET /readyz` with `--ready`. ADR-0117 exempts both paths from the
  Host allowlist, and no `Origin` is sent. HTTP goes through `ureq`, already a restactd dependency,
  and redirects are not followed.
- Exit 0 on a 200, silently; 1 otherwise, with one stderr line; 2 for a usage or configuration
  error. Docker treats any non-zero exit as unhealthy, so finer codes would carry nothing.
- The images use `HEALTHCHECK CMD ["restactd", "healthcheck"]` and drop curl from the runtime
  image, which leaves one tool fewer for anyone who gets code execution in the container.
  `ca-certificates` stays.
- Name resolution counts against `--timeout`. A resolution that misses the deadline is exit 1,
  because the host cannot be told apart from a dead one; a resolver error is exit 2.
- `--timeout`, like `token mint`'s `--ttl`, takes a separate value that starts with `-`, so a
  negative duration reaches the duration parser and is refused there with exit 2. Every other
  option refuses a separate value starting with `-` as a usage error.

`restactd token mint --sub S [--role R]... [--group G]... [--scope S]... [--claim K=V]... [--ttl D] [--json]`
prints an HS256 bearer token.

- The secret is read through the server's own `check_auth_env()`, so a blank, short or non-Unicode
  secret refuses the same way, and a token minted here verifies on a server with that environment.
  The secret never comes from argv. No secret configured is exit 2.
- The claims are built with the verifier's claim names and signed with the server's
  `auth::mint_hs256`, so the command and the verifier cannot disagree.
- These subjects are refused with exit 2: the empty string; `anonymous`, which the host reserves;
  a subject that is blank or has leading or trailing whitespace; anything starting `client:`, the
  delegated-client namespace (ADR-0109); anything containing a control or format character.
- `--claim K=V` adds a string claim that a `claim:K=V` matcher reads. A reserved claim name is
  refused with exit 2: `sub`, `exp`, `iat`, `nbf`, `aud`, `iss`, `prefix`, `act`, `grant`,
  `roles`, `groups` and `scope`. An extra claim can never displace an identity, time, sub-token or
  delegation claim.
- `--ttl` takes a whole number and one unit, `s`, `m`, `h` or `d` (`90s`, `12h`, `7d`). The
  default is 1 hour, the cap is 30 days and zero is refused, each refusal exit 2. An HS256 token
  cannot be revoked short of rotating the secret, so the cap bounds how long a leaked one stays
  good. `--timeout` on `healthcheck` and `checkpoint` uses the same grammar.
- The token alone goes to stdout. `--json` prints `{"token": "...", "expiresAt": N}`, where
  `expiresAt` is unix seconds and equals the token's `exp`.

Only someone who can already read the server's environment (a shell in the container, the
operator) can run `token mint` with the secret, and that person can already mint tokens. The
command removes the need to copy the secret out of the container. `healthcheck` sends no
credential, so whatever answers its probe learns nothing; ADR-0125's live checkpoint, which sends a
bearer, follows no host name for that reason. Neither command opens a store or builds an executor,
so the two backends cannot differ here.

## Alternatives considered

- Server settings on argv (`--bind`, `--data-dir`). Lost: the worker re-exec passes no argv, so
  such a setting would silently not reach the worker, and env and argv would be two sources of
  truth.
- lexopt (0.3, no dependencies) or a hand-rolled `std::env::args` loop. Lost: help, version output,
  usage errors, suggestions and command dispatch would all be hand-written and grow with every
  command, and the `restact` client uses clap anyway, so the two binaries would parse differently
  to save five small crates. The clap builder API without derive saves one proc-macro crate for
  noticeably more verbose code. argh, pico-args and bpaf have smaller trees but non-standard help
  and exit conventions, and would still be a second parser.
- Build information in discovery, a response header or a `/version` route. Lost: it hands a remote
  attacker an exact fingerprint (commit and features), and an operator already has `--version` and
  the boot log.
- A build timestamp in the version line. Lost: builds would stop being reproducible.
- The ancestry audit as an env mode (`RESTACT_ANCESTRY_AUDIT=only`). Lost: an env mode is a
  second way to run the binary as something other than a server, needs its own refusal for unknown
  values, and hides in a container spec where a command reads plainly.
- `healthcheck --url`. Lost: the probe is for the local server, whose address `RESTACT_BIND`
  already gives, and a URL option would make it a general HTTP client in the image.

## Consequences

- `restactd` with an argument it does not know exits 2 instead of serving. No in-tree caller passes
  one: the `Dockerfile` has `ENTRYPOINT ["restactd"]` and no `CMD`.
- The first stdout line of a serving host is the version line, for embedders calling
  `restactd::run` too.
- clap adds five crates (`clap`, `clap_builder`, `clap_derive`, `clap_lex`, `strsim`), all under
  licences `deny.toml` allows, and one more family to watch for advisories.
- Coverage: `host/tests/cli_478_version_help.rs` and `build_info_478.rs` (D1 to D3),
  `cli_healthcheck.rs` and `cli_token_mint.rs` (D4), the audit on the filesystem store and
  PostgreSQL (ADR-0118 D11), the ADR-0100 print allowlist for every new print site, and the
  `spike-smoke.sh` assertions on `--version` and the boot line.

## Channel reach

- HTTP API: unchanged. `healthcheck` uses `/healthz` and `/readyz` as they are, and no build
  information is added.
- restact-mcp bridge: unaffected, and it gains no tool.
- `plugins/` skills: `restact-host-config-deploy` mentions `restactd --version` and, in the Docker
  reference, the image's `restactd healthcheck`. `restactd token mint` replaces a `mint-hs256-token.sh` helper.
- Embedders: one more stdout line before the banner. Their own binaries carry
  none of the commands (D1).

## Residual risk

- Out-of-tree callers that pass arguments to `restactd` (a custom container `CMD`, a systemd unit
  with stray arguments) exit 2 instead of serving. It shows at once.
- A build with no git, no packaging data and no `RESTACT_BUILD_COMMIT`, such as one from a source
  archive, prints `dev commit=unknown`. Its line still names the target and features.
- `-dirty` reflects the tree when the build script last ran. Editing only files outside `host/`
  after a clean build does not rerun it.
- With a host name in `RESTACT_BIND`, another process can answer the probe: the server's bind takes
  the first resolved address it can bind, skipping one another process holds (restact#555), while
  `healthcheck` tries them in order. No credential is sent, so the cost is a wrong health answer.
- `restactd audit ancestry` checks for `RESTORE-IN-PROGRESS.json` only when it starts, so a
  restore that begins after that check is not seen. The window is narrow: it takes two operator
  commands at once on a stopped host.

## References

restact#478, restact#505, restact#392, restact#485, restact#506, restact#507, restact#515,
restact#523, restact#555. ADR-0052, ADR-0100, ADR-0109, ADR-0117, ADR-0118, ADR-0125.
`docs/configuration.md`, `docs/operate/docker.md`.

---
status: accepted
amends: [122]
summary: >-
  The restact client is the package restact in cli/: a client-core library, the restact binary, and
  the former bridge as the restact mcp subcommand. Client variables (RESTACT_URL, RESTACT_TOKEN,
  RESTACT_CONTEXT, RESTACT_CONFIG, RESTACT_MCP_*) are disjoint from the host's. Tokens never ride on
  argv and never leave their own origin. Exit codes 0 to 5 and 130; contexts live in a TOML file.
---
# ADR-0128 — The restact client (restact#486)

Amended by [ADR-0192](0192-restact-grant-contexts.md): D3 gains a third credential source, a grant context whose token the server mints at the exchange. On such a context `RESTACT_TOKEN` is refused, a token stored beside a grant file is refused, and the grant secret is never printed and goes only to its own origin.

Proposed 2026-10-27; accepted 2026-10-27. From the client design of 2026-10-20 and the bridge-plaintext ruling of
2026-10-27 (restact#640). Driven by restact#486, restact#376 and restact#589. Amends
[ADR-0122](0122-mcp-bridge-rename.md): the bridge it renamed is now the `restact mcp` subcommand, and the
`restact-mcp` package and binary are gone. [ADR-0124](0124-restactd-command-line.md) is the server's side of
the command line; this record is the client's. No feature token, no discovery change, and nothing here is
reachable over HTTP: the client only consumes what a server already advertises.

## Context

Using a REST:ACT server meant `curl` and a set of shell scripts. `curl` expands `{id}` unless told not to
(`-g`), puts a bearer on the process list when it is passed with `-H`, follows redirects when asked and
prints terminal control characters from a hostile body without comment. The scripts hid some of that but
only for a few verbs, and they were not a tool a user could install.

Separately, the MCP bridge (`mcp/`, package `restact-mcp` since ADR-0122) already held a protocol-generic
HTTP client: discovery, invocation, deploy, route building, problem parsing. A command line needed the same
code.

Five questions needed one answer each: where the client lives and what the bridge becomes, which
environment variables belong to the client and which to the host, how a token is stored and where it may be
sent, what a script can rely on from the exit status, and where a user keeps named servers.

## Decisions

### D1. One package, three parts

The package is `restact`, at `cli/`, and a workspace member. It holds:

- a library, the client core: `HostClient`, the discovery types, the protocol half of problem parsing and
  route building, and `resolve_route_kind`. It has no MCP dependency, and its request-capturing mock host is
  behind the `testing` feature.
- the `restact` binary, whose commands are listed in [`docs/cli.md`](../../docs/cli.md);
- the bridge, in `cli/src/mcp/` behind the cargo feature `mcp` (on by default), run as `restact mcp`.
  Its tokio, rmcp and axum stack starts only inside that subcommand. A build without the feature exits 2 from
  `restact mcp`, naming the feature.

The `restact-mcp` package and binary are deleted. What named the bridge, not the binary, stays: the
`RESTACT_MCP_*` variables, the MCP `serverInfo` name `restact-mcp` and the `restact-mcp:` resource scheme
(ADR-0122). `restact mcp` takes `--url` and `--context` like any command. When `RESTACT_MCP_HOST_URL` and
`RESTACT_MCP_HOSTS` are both unset, the bridge's host and bearer come from the selected context. Setting
either variable means the config file is not read and no stored token is borrowed.

Both the library and the binary take the workspace version, in lockstep with `restactd`.

### D2. Client and host environment names do not overlap

`restactd` owns `RESTACT_*` as tabulated in [`docs/configuration.md`](../../docs/configuration.md), plus
the exact name `RESTACT_MCP` (the ADR-0093 facet switch). The client owns `RESTACT_URL`, `RESTACT_TOKEN`,
`RESTACT_CONTEXT`, `RESTACT_CONFIG` and every `RESTACT_MCP_*` name; the test-only `RESTACT_TOKEN_*` and
`RESTACT_TEST_PORT` stay where they are. The host never reads a `RESTACT_MCP_*` name: a future facet
setting would otherwise take the obvious name and silently collide with the bridge, so host facet settings
use `RESTACT_FACET_MCP_*`. `restactd`'s own subcommands read host names only, which is why
`restactd checkpoint` takes its bearer from `--token-stdin` and not from `RESTACT_TOKEN` (ADR-0125).

The client variables are tabulated in `docs/cli.md`, not in `docs/configuration.md`, which stays the host's
reference. `make check-env-namespaces` (in `STATIC_GATES`, with a self-test) enforces the rule: it collects the
`RESTACT_*` names that appear as whole string literals in `host/src` and in `cli/`, and fails on any name
both read and on any `RESTACT_MCP_*` name the host reads, except the exact name `RESTACT_MCP`
(ADR-0093). A name in a line comment (a line starting `//`) or inside a longer string is prose and does not count.

### D3. Tokens

- A token comes from `RESTACT_TOKEN`, then from the selected context's stored token. There is no
  `--token VALUE` flag, because argv is visible to every local user. `context add --token-stdin` reads
  one line from stdin.
- A token reaches only its own origin. A stored token is sent only to its own context's URL; with
  `--url` or `RESTACT_URL` only `RESTACT_TOKEN` is used. Redirects are never followed (a 3xx is reported with
  its `Location`, exit 1), so a bearer cannot reach a second origin through a redirect.
- A URL that comes from the config file needs a trusted config file before a token goes to it: owned by
  the user or root and not writable by group or others. Whoever can edit that file can otherwise point a
  context at a server they run and collect the token. Exit 2.
- `credentials.toml` (mode 0600, in the config directory) is refused when other users can read or write it,
  when another user owns it, or when it is a symlink. Exit 2.
- A token is never sent over plain `http://` to a host that is not loopback (`localhost`, `127.0.0.0/8`,
  `[::1]`), unless the context sets `allow-plaintext = true`. Exit 2.
- The bridge follows the same plaintext rule for `RESTACT_MCP_HOST_URL` and `RESTACT_MCP_HOSTS`: a
  non-loopback `http://` host that a bearer would reach is refused unless `RESTACT_MCP_ALLOW_PLAINTEXT` is
  set (restact#640).
- Under `RESTACT_MCP_LISTEN` the context supplies the bridge's URL only. A stored token there would become
  the fallback identity of every HTTP client that connects without a bearer of its own. An explicit
  `RESTACT_MCP_BEARER` is the operator's choice and still works once `RESTACT_MCP_ALLOW_SHARED_LISTENER`
  acknowledges that every local user and process that can reach the listener shares it.
- A token is never printed. `context show` says `stored`; `-v` omits the `Authorization` header.

Minting a token is a server-side task (`restactd token mint`); the client does not mint.

### D4. Exit codes

| Code | Meaning |
|---|---|
| 0 | Success. |
| 1 | The server refused or failed the request, or a 3xx was not followed. A verb's own error is also 1. |
| 2 | Usage or local configuration error, including each refusal in D3. |
| 3 | The server does not support it: a feature not advertised, a 501, or a 404/405 where absence is not proof (deploy, verb properties), or a source language it does not accept. |
| 4 | 401 or 403. |
| 5 | Transport: connect, TLS, timeout, a response over `--max-bytes`, an unreadable response. A request body over the cap is a usage error, exit 2. |
| 130 | Interrupted. |

The helper scripts used 0, 1 and 2. The client keeps those meanings and splits 1 so a script can tell
"the server said no" from "the server cannot do this" from "I could not reach it". The server's problem
document is printed on stderr, or in the `--json` error object.

### D5. Contexts live in a TOML file

`config.toml` holds `current-context` and `[contexts.NAME]` tables (`url`, optional `allow-plaintext`). It
sits at `$RESTACT_CONFIG` if set, else `$XDG_CONFIG_HOME/restact/config.toml`, else
`~/.config/restact/config.toml` (also on macOS). `credentials.toml` sits beside it, one `token` per
context. Both are written by `context add|use|rm`; hand edits are allowed but comments are not kept on the
next write. The directory is created 0700. No directory-local config is ever read, so a cloned repository
cannot point the client at another server.

Target precedence, first set wins: `--url`, `--context`, `RESTACT_URL`, `RESTACT_CONTEXT`, the config's
`current-context`, then `http://127.0.0.1:8080`.

### D6. The client is protocol-generic

It uses the draft, the registries and the discovery document, and nothing that only the reference host
does. Feature tokens decide availability, `acceptedSourceLanguages` decides what `deploy` takes, and the
discovery `verbs` list decides `call`'s method. It never builds a URL by globbing: `{id}` is
percent-encoded once.

## Alternatives considered

- **Three packages** (a client library, the CLI, and the bridge). One more crate name to propose,
  publish and version for a library nobody outside the project has asked for. Rejected.
- **One package from the start**, growing the CLI inside `mcp/`. No extraction work, but the CLI would sit
  beside about 23 thousand lines of bridge code and the directory name would stop matching the package. It
  was the fallback if two packages proved too many moving parts. Two packages were built first and merged
  into one at absorption.
- **Keep the CLI as shell scripts.** The traps (`-g`, argv tokens, terminal output) are the reason for a
  binary. Rejected; the scripts are deleted.
- **JSON for the config.** Zero new crates, but TOML reads and edits better by hand and matches the Rust
  tooling users already run. Rejected; TOML costs one direct dependency (`toml`, behind the `cli` feature)
  and five transitive crates, none in `restactd`.
- **Generating the script-verb editor types from `wit/`** (restact#483). A generator would keep the `.d.ts`
  and `.pyi` files in step with the WIT for free. Rejected, because the runners' script bindings are not a
  1:1 projection of the WIT: names change (`get-at` is `obj.getAt` in JS and `obj.get_at` in Python),
  shapes change (string payloads, options objects, `null` against `undefined`), a binding can land in
  one tier before the other, and the runners add names the WIT lacks (`console.log`). A generator would need
  a hand-kept override table covering most entries, so the table plus hand-written types is simpler and
  reads better in an editor. The types are `sdk/js/restact.d.ts`, `sdk/python/restact.pyi` and
  `sdk/python/__builtins__.pyi`. The cost is a gate, `make check-verb-types`
  (`scripts/check-verb-types.py`), that compares `sdk/bindings.json` with the guest-imported `wit/`
  interfaces, the two runners' sources and the type files in both directions. It fails on a WIT function
  without a row, a declared name the runner does not install, an invented name, or an exemption that has gone
  stale, and each null side needs an issue number or a stated reason. It matches runner source text, so a
  refactor of how the runners register names can fool it until its patterns are updated; its self-test
  limits that.
- **A `--token` flag.** Easier in one-liners, and visible in the process list. Rejected for
  `RESTACT_TOKEN`, `--token-stdin` and the credentials file.
- **A stored token for ad hoc targets.** `restact --url https://other.example get x` would send the
  current context's token to `other.example`. Rejected (D3).
- **Following redirects.** REST:ACT needs none, and each followed redirect is a chance for a bearer to
  reach a second origin. Rejected.
- **One shared `RESTACT_*` namespace with a convention.** A convention does not stop a host facet setting
  from taking `RESTACT_MCP_*`; a disjoint set and a gate do (D2).

## Consequences

- Users get one command that works against any compliant server, and the quickstart no longer needs
  `curl -g`.
- The bridge has one name in every place a user sees it, and one fewer binary to ship. Plugin hosts that ran
  `restact-mcp` run `restact mcp`; the bootstrap script fetches a `restact` release asset.
- The `restact` library is an internal API. It is not promised to third parties.
- The `mcp` feature drags rmcp, axum and tokio's multi-thread runtime into a default build of the CLI.
  `--no-default-features --features cli` builds the binary without them; it still links tokio, with a
  current-thread runtime.
- Where the shipped command line differs from the approved design, the shipped behavior is the reference
  and `docs/cli.md` describes it:
  - `discover` adds a `url` line and lists up to 50 verbs (route, kind, the first 80 characters of the
    description) after the count. `discover --json` prints the whole document, the same as `--raw`.
  - `context add` takes `--allow-plaintext`; the design set `allow-plaintext` only in the file.
  - `context add` drops the stored token when the URL's origin changes.
  - `--update` refuses the descriptor options (`--kind` through `--runs-as`) with exit 2; `--lib` still
    applies.
  - `ls objects --filter` needs the server to advertise `object-query`.
  - Plain-`http://` targets bypass ambient proxies (`HTTP_PROXY` and the like), which would see the bearer.
  - `--json` takes an optional `=BOOL` (`--json=false`) and does not take a separate value.
  - `--timeout SECS` and `--max-bytes N` are global flags. `-V` is `--version`.
  - `admin reown` has `--yes`: a real move asks, a dry run does not.
  - `restact mcp` is a command in the table, with the context rules of D1.
  - The config-file trust check (D3) is not in the design.
  - Every other §3.1 row agrees with `--help`, `--lib` included.
  - The retired plugin scripts did two things the CLI does not: `discover.sh` printed `consistency`,
    `accessorDispatch`, `lifecycleHooks`, each verb's binding and a feature count, and sorted the features
    one per line, and `deploy-verb.sh`
    took `--lang` and accepted `.mjs`. `deploy` takes `.wasm`, `.js` and `.py` only; any other extension is
    exit 2.

## Channel reach

- **HTTP API:** unchanged. The client is a consumer; it adds no endpoint and no discovery field.
- **Bridge:** `restact mcp` replaces `restact-mcp`. Tool names, tool behavior and the MCP protocol surface
  are unchanged; the host and bearer defaults can now come from a context.
- **plugins/ skills:** the client plugin's skills teach `restact` for deploy, call, discover and data
  access, and the helper scripts are removed. The `.mcp.json` entry runs the `restact` bootstrap with the
  `mcp` argument.
- **Docs:** [`docs/cli.md`](../../docs/cli.md) is the reference; the quickstart and README use `restact`
  and keep `curl` where the raw protocol is the point.
- **Embedders:** an embedder of `restactd::run` is unaffected.

## Residual risk

- The client's defenses against a hostile server (terminal sanitizing, body caps, no redirects) are tested
  against a fixture, not against every terminal emulator's escape handling.
- The namespace gate reads string literals, so an indirect read (a name built at runtime) escapes it.
- A token in `RESTACT_TOKEN` is visible to other processes of the same user through the environment of the
  process, as with any environment secret.
- A plaintext opt-out (`allow-plaintext`, `RESTACT_MCP_ALLOW_PLAINTEXT`) moves the risk to the operator who
  sets it.

## References

restact#486, restact#376, restact#589, restact#640. The plaintext rule for `RESTACT_MCP_HOST_URL` and
`RESTACT_MCP_HOSTS` (D3) is implemented in `check_plaintext_targets` (`cli/src/mcp/mod.rs`; a context-supplied target is checked in `cli/src/mcp/target.rs`). ADR-0093, ADR-0122, ADR-0124, ADR-0125. [`docs/cli.md`](../../docs/cli.md),
[`cli/docs/mcp/README.md`](../../cli/docs/mcp/README.md), [`cli/CLAUDE.md`](../../cli/CLAUDE.md).

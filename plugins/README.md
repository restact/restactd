# REST:ACT agent plugins

Choose the client plugin to work with a running REST:ACT server, the builder plugin to build
an application or host, or install both. Each plugin groups related [Agent Skills](https://agentskills.io)
(`SKILL.md` files). **Claude Code** installs plugins through its marketplace. **OpenAI Codex CLI**
and **Cursor** load skills from `.agents/skills/`.

| Plugin | Audience | Skills |
|---|---|---|
| [`restact-client`](restact-client/README.md) | an agent **using** a live REST:ACT server (only needs a URL) | http-basics · auth-tokens · publish-verbs · data-plane · schedules-events |
| [`restact-builder`](restact-builder/README.md) | an agent **building** a REST:ACT system (embedding the host, apps from verbs, Rust SDK, conformance, deployment) | embed-host · build-application · rust-verb-sdk · conformance-validation · host-config-deploy |

The plugins use distinct skill names, so they can share a directory. The skills check
`/.well-known/restact` to find out which features a server supports before using them.
This lets the same skills work with different REST:ACT implementations.

`restact-client` also includes an **MCP server** (`.mcp.json` and
`mcp/restact-bootstrap.sh mcp`). In Claude Code, installing `restact-client` gives the agent
`mcp__restact__*` tools for your chosen server. See "MCP bridge" below for connection settings.

## Install

**Claude Code** users can add the marketplace once, then run the install command for each
plugin they want. The marketplace file is `.claude-plugin/marketplace.json` at the repository
root. Each entry's `source` uses an explicit `./plugins/<name>` path because Claude Code
rejects bare names supplied through `metadata.pluginRoot`.

```
/plugin marketplace add restact/restactd      # or a local path to a checkout
/plugin install restact-client@restact
/plugin install restact-builder@restact
```

**Codex CLI and Cursor** load `.agents/skills/` automatically. Choose one of the
following installation methods. The global example installs both plugins for all your projects.

```sh
# from a checkout — per-project:
./plugins/install-skills.sh --plugin restact-client --project /path/to/your/project
# or for every project (installs to ~/.agents/skills):
./plugins/install-skills.sh --global
# no permanent checkout? one-liner:
git clone --depth 1 https://github.com/restact/restactd /tmp/restact \
  && /tmp/restact/plugins/install-skills.sh --plugin restact-client --project .
```

Use `--mode symlink` to pick up edits in your checkout immediately. Use `--check` to see which
skills are current, outdated, locally modified or missing. It exits with a nonzero status if any
are outdated. To remove the selected skills, use `--uninstall`. The installer tracks its changes
in `.agents/skills/skills-lock.json` and preserves entries from other sources.

## Update

- Claude Code: `/plugin marketplace update restact`. An installed plugin changes when its `version` does; a marketplace added from a local path loads the current files.
- Codex/Cursor: `git pull` the checkout, re-run `install-skills.sh` (it refuses
  to clobber skills you edited locally unless `--force`).

## MCP bridge (restact-client)

`restact-client` bundles a live MCP server: its
[`.mcp.json`](restact-client/.mcp.json) points Claude Code at
[`restact-client/mcp/restact-bootstrap.sh`](restact-client/mcp/restact-bootstrap.sh)
with the argument `mcp`, which resolves a `restact` binary (the `cli/` crate; the
bridge is its `mcp` subcommand, see `cli/docs/mcp/README.md` and `cli/CLAUDE.md`)
and `exec`s it as `restact mcp`. No env is baked into
`.mcp.json`; `RESTACT_MCP_HOST_URL` / `RESTACT_MCP_BEARER` / etc. pass through
from whatever environment Claude Code launches the server in. With those unset
the bridge uses the selected `restact` context and its stored token, and with
no context either, `http://127.0.0.1:8080` with no stored token (see the
list in [`restact-client/README.md`](restact-client/README.md)). To run the bridge on a grant context,
set `RESTACT_CONTEXT=AGENT` in that environment; `.mcp.json` stays context-free.

The bootstrap script's resolution order, in `plugins/restact-client/mcp/restact-bootstrap.sh`:

1. `RESTACT_MCP_BOOTSTRAP_BIN` env override — if set, `exec` it directly (used
   by `scripts/plugins-e2e.sh` and dev checkouts that already have a build;
   skips everything below).
2. Otherwise, read the pinned release from `restact-pins.env` (below),
   detect the platform's Rust target triple, download
   `restact-<tag>-<target>.tar.gz` from that GitHub Release into
   `${XDG_CACHE_HOME:-$HOME/.cache}/restact/restact/<tag>/`, verify it
   against the pinned sha256, and unpack — a cache hit skips the download
   entirely. The tarball unpacks to `restact-<tag>-<target>/` and the script execs its `bin/restact`; a flat layout falls through to step 3. The download tries an unauthenticated `curl` of the public release URL first, then
   `gh release download` when `gh` is on PATH, then the GitHub API asset
   endpoint with `GITHUB_TOKEN`/`GH_TOKEN` (never echoed). Those two only help when the release is not
   publicly reachable, for example on a network that blocks unauthenticated
   github.com downloads, or in a copy whose `REPO` points at a private
   repository; with none of those working, it goes to step 3.
   `RESTACT_MCP_RELEASE_BASE_URL` (default
   `https://github.com/restact/restactd/releases/download`) overrides the base
   the first attempt fetches `<base>/<tag>/<asset>` from; curl accepts
   `file://`, which `scripts/plugins-e2e.sh` uses for a local fixture. The
   pinned sha256 gates whatever any path fetched, so the override cannot
   run an unverified binary.
3. A no-release-yet tag, an unsupported platform, or a failed download
   falls back to
   `cargo install --locked --rev a05aa521ba71d8e00f79fd38694896edbdbb0ea6 --git https://github.com/restact/restactd restact`, so the build
   uses the committed `Cargo.lock` rather than resolving dependencies afresh. It builds the
   commit the release tag points at (`RESTACT_MCP_RELEASE_REV`), else the
   tag, else `HEAD` when no release is pinned, into
   `cargo-install/<commit|tag|head>/` under the same cache dir, so a build of
   an older pin is never run once the pins move. It sets
   `CARGO_NET_GIT_FETCH_WITH_CLI=true` so the fetch uses your git credential
   helper. A sha256 mismatch is a hard failure: the bootstrap exits nonzero
   and never runs the download or builds from source instead, because a
   mismatch means the download or the pin is wrong. Every diagnostic goes to
   stderr; stdout is reserved for the MCP stdio JSON-RPC channel the whole
   script exists to hand off to.

**First connection.** If the bootstrap needs to build restact and its dependencies from source,
the first connection can take several minutes. Later connections reuse the cached binary.
See [`restact-client/README.md`](restact-client/README.md) for how to set `MCP_TIMEOUT`
and reconnect after the build.

**Intel Macs** have no prebuilt, so the bootstrap always builds from source
(a shell running under Rosetta on Apple silicon is detected and gets the
arm64 prebuilt). Build once ahead of time instead of during the first MCP
connect:

```sh
export CARGO_NET_GIT_FETCH_WITH_CLI=true
cargo install --locked --rev a05aa521ba71d8e00f79fd38694896edbdbb0ea6 --git https://github.com/restact/restactd --root "${XDG_CACHE_HOME:-$HOME/.cache}"/restact/restact/cargo-install/a05aa521ba71d8e00f79fd38694896edbdbb0ea6 restact
```

The release ritual keeps that commit and cache directory equal to the pins, so
the bootstrap picks the binary up from there with no override. Set
`RESTACT_MCP_BOOTSTRAP_BIN` only for a binary you built somewhere else.

## Release ritual (restact binaries)

The pin the bootstrap script above reads lives at
[`restact-client/mcp/restact-pins.env`](restact-client/mcp/restact-pins.env)
(a shell-sourceable file — see its header comment for the full contract) and
is refreshed by hand after each release, not automatically:

1. Push a `v*` tag. [`.github/workflows/release.yml`](../.github/workflows/release.yml)
   builds `restact` for three targets (linux x86_64/aarch64, macOS
   aarch64, all native — no cross toolchain), packages each as
   `restact-<tag>-<target>.tar.gz`, and attaches all three tarballs plus one
   `checksums.txt` to the GitHub Release for that tag.
2. Run `./plugins/tools/update-restact-pins.sh <tag>` locally. It downloads the
   release's `checksums.txt` (`gh release download`, falling back to a plain
   `curl` of the public download URL) and rewrites `restact-pins.env` with
   the tag, the commit it points at on GitHub (asked of the API via `gh`, else
   `git ls-remote`, never a local tag; `--rev <commit>` sets it) and one
   sha256 per target. It also pins the install commands in `plugins/**/*.md`
   (the skills and this file) by commit: each gets `--rev <commit>` right after
   `--locked`, and a `--root` under the `head` cache dir or the previous
   commit's moves to this commit's, because a tag can move and a commit cannot.
   An install command sits on ONE line, as a fenced line or one inline span.
   The check reads each line alone, refuses a command that follows a line
   ending in a backslash, and refuses any line that names the git flag,
   names the repository beside cargo or install, or names the crate beside
   `cargo install`, unless it is exactly the canonical command. The only
   `--root` allowed is the XDG cache path ending in `cargo-install/<commit>`
   (`head` when no release is pinned). The updater pins only a command it reads
   exactly, and `--check` refuses any other. The check cannot see shell state
   set elsewhere (aliases, functions, variables, words spliced on purpose), so
   review the commands themselves.
   `--check` verifies the pins file against a checksums.txt and those
   commands against the commit, without writing (used by the fixture test
   below). `make plugins-check` fails when the commands and the pins file
   disagree.
3. Review the diff (a real sha change per target, the new tag, and
   `RESTACT_MCP_RELEASE_REV` the commit the tag points at) and commit it.
   Do this before the next `v*` tag: once an earlier `v*` tag exists, the
   release preflight (`scripts/release/preflight.sh`, in its tag mode) refuses a tag
   while these pins are empty, `RESTACT_MCP_RELEASE_TAG` does not name another
   `v*` tag in the repository (not necessarily the latest), the rev is not
   that tag's commit, or a digest is malformed.
4. In the same pull request, raise `version` in
   [`.claude-plugin/marketplace.json`](../.claude-plugin/marketplace.json) and in
   both `plugins/*/.claude-plugin/plugin.json` (the three must agree). Claude Code
   keeps an installed plugin unchanged until that field changes, so without it
   installed users get neither the new pins nor changed skills.

**Without pins:** an empty `RESTACT_MCP_RELEASE_TAG`, rev and `SHA256_*` values
mean that no release is pinned, and the bootstrap builds `HEAD` from source. Each
launch then prints a stderr line naming the build unpinned, with the commit and
the build date, and how to rebuild.

**Between a tag and its pins commit** the pins still name the previous release,
so users run that release's bridge, while the skills on `main` may already
describe the new one. Do steps 2 to 4 as soon as the release is published.

The updater itself is covered by a network-free fixture test
(`plugins/tools/test-update-restact-pins.sh`, driven off
`plugins/tools/testdata/checksums-fixture.txt`), wired into
`make plugins-check` via `tools/lint-skills.sh`.

## Nightly prereleases

The release workflow checks for changes every Monday at 06:23 UTC. If the branch has changed
since the last prerelease, it builds the conformance runner and fixtures. You can also request a
build on demand through the `nightly` channel. Both use `main` and produce Linux x86_64 assets
only. These builds omit attestations, images and the docs site.

Private repositories enable these builds automatically. For a public repository, set
`NIGHTLY_PRERELEASE` to `true` in any letter case (`True` and `TRUE` both work). If you unset it
or choose another value, scheduled builds stop and a manual `nightly` dispatch fails in `preflight`.
Previously published builds remain available.

Each nightly gets a tag, `nightly-YYYYMMDD`, and a second build on the same day gets `nightly-YYYYMMDD.2`, then `.3`.
The version in the file names is the workspace version followed by `nightly` and the same suffix. A workspace at
`X.Y.Z` gives `X.Y.Z-nightly.YYYYMMDD[.N]`, for example `0.1.0-nightly.20261112`. A workspace at `X.Y.Z-rc.N` gives
`X.Y.Z-rc.N.nightly.YYYYMMDD[.N]`, for example `0.1.0-rc.1.nightly.20261112`, which sorts after `rc.1` and before
`rc.2`. No other workspace version builds a nightly. The binaries inside print the workspace version, the `rc` label
included.

To use one, download the Linux x86_64 conformance runner and check it against `checksums.txt`:

```sh
gh release download nightly-20261112 -R restact/restactd \
  -p 'restact-conformance-v*-x86_64-unknown-linux-gnu.tar.gz' -p checksums.txt
sha256sum -c --ignore-missing checksums.txt
```

After publishing a new nightly, the workflow deletes nightly prereleases and their tags older
than 90 days. It always keeps the newest one. If publishing stops, cleanup stops too.

## Repo development

Plugins are validated in CI (`make plugins-check`) and exercised end-to-end
against a locally built host (`make plugins-e2e`):

- `make plugins-sync` — re-copy vendored files (x-restact schema,
  `check_discovery.py`, verb templates) from their canonical sources per
  [`tools/vendored.manifest`](tools/vendored.manifest). Never edit a vendored
  copy by hand.
- `make plugins-check` — skill lint (strict YAML frontmatter via PyYAML, which it
  requires; path references, body
  budget), shellcheck, vendored-copy drift, and the distilled-sources review gate
  (`tools/check-sources-reviewed.sh`). `tools/distilled-sources.map` lists each canonical
  doc (e.g. `docs/http-api.md`) and the hand-distilled cheat-sheets derived from it. When a
  branch's commits (since `origin/main` locally; the pull request's own commits or the pushed
  range in CI) change a listed doc, the gate fails unless the same commits edit one of its
  sheets or one commit message carries a `Plugins-Reviewed: <what you checked>` trailer.
  Locally it needs `origin/main`; `make plugins-sources-check PLUGINS_RANGE=<revision range>` checks any
  range. Adding a canonical doc is an edit to the map, and an edit to the map needs the trailer.
- `make plugins-e2e` — boots a host (auth on, strict binding) and drives the
  client plugin's commands (`restact discover`, `restactd token mint`,
  `restact deploy`, `restact call`) through discover → verify → mint → deploy → invoke,
  including the negative paths, plus (M5) builds `restact` and drives the
  bootstrap script (via `RESTACT_MCP_BOOTSTRAP_BIN`, no network download) as an
  MCP client over stdio — asserting a deployed verb shows up in `tools/list`,
  stdout stays protocol-pure, and tool schemas are enriched from the host's
  own `/openapi.json`.

Keep each skill self-contained. If it needs another skill in the same plugin, use a relative path
like `../restact-auth-tokens/...`. Claude Code caches the entire plugin and the installer copies
its skills together, so sibling paths work in both layouts. Refer to skills in other plugins by
name only and say "if installed".

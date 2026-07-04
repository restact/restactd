# REST/ACT agent plugins

Two plugins of [Agent Skills](https://agentskills.io) (`SKILL.md`) that teach
AI coding agents to work with REST/ACT — usable from **Claude Code** (plugin
marketplace), **OpenAI Codex CLI**, and **Cursor** (both load `.agents/skills/`).

| Plugin | Audience | Skills |
|---|---|---|
| [`restact-client`](restact-client/README.md) | an agent **using** a live REST/ACT server (only needs a URL) | http-basics · auth-tokens · publish-verbs · data-plane · schedules-events |
| [`restact-builder`](restact-builder/README.md) | an agent **building** a REST/ACT system (embedding the host, apps from verbs, Rust SDK, conformance, deployment) | embed-host · build-application · rust-verb-sdk · conformance-validation · host-config-deploy |

Skill names are globally unique, so both plugins coexist in one skills
directory. Skills are **discovery-driven**: they gate every behavior on the
server's advertised `/.well-known/restact` features, so they work against any
compliant server, not just this repo's reference host.

## Install

**Claude Code** (plugin marketplace — the `.claude-plugin/marketplace.json` at
this repo's root):

```
/plugin marketplace add cognitivegears/rest_act     # or a local path to a checkout
/plugin install restact-client@restact
/plugin install restact-builder@restact
```

**Codex CLI / Cursor** (copies skills into `.agents/skills/`, which both load
automatically):

```sh
# from a checkout — per-project:
./plugins/install-skills.sh --plugin restact-client --project /path/to/your/project
# or for every project (installs to ~/.agents/skills):
./plugins/install-skills.sh --global
# no permanent checkout? one-liner:
git clone --depth 1 https://github.com/cognitivegears/rest_act /tmp/rest_act \
  && /tmp/rest_act/plugins/install-skills.sh --plugin restact-client --project .
```

`--mode symlink` keeps a checkout live-editable; `--check` reports
up-to-date / outdated / locally-modified per skill (non-zero exit on outdated —
CI-friendly); `--uninstall` removes them. State lives in
`.agents/skills/skills-lock.json` (entries from other skill sources are
preserved).

## Update

- Claude Code: `/plugin marketplace update restact` (plugins refresh from the repo).
- Codex/Cursor: `git pull` the checkout, re-run `install-skills.sh` (it refuses
  to clobber skills you edited locally unless `--force`).

## Repo development

Plugins are validated in CI (`make plugins-check`) and exercised end-to-end
against a locally built host (`make plugins-e2e`):

- `make plugins-sync` — re-copy vendored files (x-restact schema,
  `check_discovery.py`, verb templates) from their canonical sources per
  [`tools/vendored.manifest`](tools/vendored.manifest). Never edit a vendored
  copy by hand.
- `make plugins-check` — skill lint (frontmatter, path references, body
  budget), shellcheck, vendored-copy drift, and the `tools/sources.lock`
  sentinel: when a canonical doc (e.g. `docs/http-api.md`) changes, the check
  fails until the derived cheat-sheets are reviewed and re-blessed with
  `./plugins/tools/sync-vendored.sh --update-lock`.
- `make plugins-e2e` — boots a host (auth on, strict binding) and drives the
  client plugin's scripts through discover → verify → mint → deploy → invoke,
  including the negative paths.

Layout rule (enforced by how installs work on every platform): **each skill
directory is self-contained or references sibling skills of the same plugin by
relative path** (`../restact-auth-tokens/...`). Claude Code caches a plugin dir
wholesale; the installer copies skills as a per-plugin set — both resolve the
same way. Never reference across plugins by path (name-only, "if installed").

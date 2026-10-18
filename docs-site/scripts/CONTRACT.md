# docs-site tooling contract

The `*.test.mjs` files beside this one are the source of truth; this file states the decisions they
encode. Run: `node --test docs-site/scripts/*.test.mjs` (from the worktree root). Node built-ins only.
Fixtures: `fixtures/gen-c4/{full,minimal}` (the tests copy them to a temp dir before mutating) and
`fixtures/sync/`.

## gen-c4.mjs

`export function generate({ root, wiringPath, minCalls = 3 }) -> string` (Structurizr DSL).
CLI: `node gen-c4.mjs [--root DIR] [--wiring FILE] [--out FILE] [--min-calls N] [--stdout]`.
Defaults: root = repo root (two levels above the script), wiring `<root>/graft/.graph/wiring.json`,
out `<root>/docs-site/build/c4/workspace.dsl` (parent dirs created). `--stdout` prints instead of writing.

Errors: a missing required source makes `generate` throw an Error whose message contains the path; the CLI
prints it to stderr and exits 2. Required: `README.md`, `host/Cargo.toml`, `host/src`,
`docs/graft-concepts` (directory), the wiring file (its message also says `make graft-build`), and
`mcp/src` when `mcp/Cargo.toml` exists.

Output: line 1 is a `//` comment containing "generated". No timestamps. Sorted and byte-stable.
Layout (tests parse this with regexes, so keep it):

- `workspace` / `!identifiers hierarchical` / `model { ... }` / `views { ... }`.
- Persons `client`, `author` (always), `agent` (iff `mcp/Cargo.toml`). Line form `<id> = person ...`.
- `restactd = softwareSystem "restactd" "<desc>"`: desc = first README prose paragraph (skip H1, badge/
  image-only lines), markdown-free, truncated to 160 chars including any ellipsis. Inside it, line form
  `<id> = container ...`: `host` (tech string contains `Rust · Wasmtime <wasmtime dep version>` and the
  `[package] version`), `verbs`, `store` (always); `jsRunner` iff `examples/js-runner`, `pyRunner` iff
  `examples/py-runner`.
- Externals `<id> = softwareSystem ...`: `idp` iff `host/src/oidc.rs` or `host/src/oidc/`; `postgres` iff
  `host/src/pg/`; `origins` iff `host/src/egress.rs`; `otel` iff `host/src/telemetry/`; `secrets` iff
  `docker-compose.openbao.yml`; `conformance` iff `conformance/Cargo.toml`.
- `verbsmith = softwareSystem` containing `bridge = container`, iff `mcp/Cargo.toml`; bridge components are
  the modules of `mcp/src` (same module rule as the host, no groups).
- Relationships, after all declarations, fully qualified: `client|author -> restactd.host`,
  `restactd.host -> <ext>` for each present external, `restactd.host -> restactd.jsRunner|pyRunner`,
  `conformance -> restactd.host`, `agent -> verbsmith.bridge`, `verbsmith.bridge -> restactd.host`.
- Host components: modules of `host/src`: each `*.rs` file (stem) or each subdirectory (collapsed to one
  module named after the dir). Excluded: `*_tests.rs`, directories `tests/` and `bin/`. Line form
  `<name> = component "<name>" "<desc>" "Rust module"` inside the `host` container, wrapped in
  `group "<Group>" { ... }`. desc = first `//!` line (`"` escaped as `\"`, empty if none).
- Groups: concept nodes `docs/graft-concepts/<slug>.md` list files as `  - path: X` entries under
  `sources:`. A module is in a concept if it is listed as its file, its `mod.rs`, or any path inside its dir.
  Priority (first wins) and display names: http-surface "HTTP surface", restact-execution-engine
  "Execution engine", capability-confinement "Capability confinement", executor-backends "Executor
  backends", discovery-gated-features "Discovery". Ungrouped: "Support". Groups are emitted in that order
  (Support last), only when non-empty; components sorted by name within a group. `verbsmith-bridge` is ignored.
- Edges: from wiring.json `edges[]`, only `relation == "calls"` and `confidence == "extracted"`. Node id is
  `path#symbol`; the module is derived from the path (`host/src/<x>.rs` or `host/src/<x>/...` ->
  `<x>`). Edges whose either end is not an included host module (tests, bin, off-disk, other crates) are
  ignored, as are same-module edges. Each remaining edge entry counts 1 for its ordered (source, target)
  pair. Pairs with count >= minCalls are emitted as `restactd.host.<a> -> restactd.host.<b> "calls (N)"`,
  sorted. The same rule over `mcp/src` yields `verbsmith.bridge.<a> -> verbsmith.bridge.<b> "calls (N)"`.
- Views. Header on one line ending `"<Key>" {`, the Key being the LAST quoted string on the line (so
  `deployment restactd "Docker" "DockerDeployment" {` is fine). Every view body has `autoLayout`.
  Keys: `SystemContext`, `Containers`, `HostComponents` (bodies `include *`), `Host<Group>` per non-empty
  group (`HostHttpSurface`, `HostExecutionEngine`, `HostCapabilityConfinement`, `HostExecutorBackends`,
  `HostDiscovery`, `HostSupport`), `VerbsmithComponents` (iff mcp; `include *`), `DockerDeployment` (iff
  `Dockerfile` exists).
  **Decision:** a `Host<Group>` view does NOT use `include *`; it has one `include restactd.host.<mod>` line
  per member plus one per direct neighbour over the kept (>= minCalls) edges, either direction.
- Deployment: `deploymentNode "<service>"` for each service key (two-space indent under top-level
  `services:`) of `docker-compose.postgres.yml` and `docker-compose.openbao.yml` that exist, plus a node for
  the Dockerfile image.

## sync-content.mjs

Manifest file = JSON ARRAY of `{src, slug, group, order, label}`. `src: "generated:c4-all-views"` marks the
generated page (never read from disk; counted in the sidebar and as a link target).
CLI: `node sync-content.mjs [--root DIR] [--manifest FILE] [--out DIR] [--c4-dir DIR] [--c4-missing
fail|placeholder] [--allow-missing] [--repo-url URL] [--base PATH]`. Added flag `--base` (default env
`DOCS_BASE`, else ''): URL prefix for rewritten page links, no trailing slash. Defaults: manifest
`<root>/docs-site/content.manifest.json`, out `<root>/docs-site/src/content/docs`, c4-dir
`<root>/docs-site/build/c4`, c4-missing `fail`, repo-url `https://github.com/stackumi/restactd`.
Errors print to stderr and exit 1 (never 0): missing src (unless `--allow-missing`), duplicate slug (message
names it), a link to a nonexistent file (names the target), a missing C4 view in fail mode (names the key).

Pipeline per page: `toStarlight` -> `convertAlerts` -> `rewriteLinks` -> `embedC4`. Output `<out>/<slug>.md`:
```
---
title: "<JSON-quoted>"
description: "<JSON-quoted>"
sidebar:
  label: "<manifest label>"
  order: <manifest order>
---
<body>
```
Before writing, wipe `<out>` except top-level `index.mdx` and `404.md`. A missing src with
`--allow-missing` writes a page (title = label) whose body contains `This page is a stub`.
`<slug>` of the generated entry gets one section `## <Key>` + mermaid fence per `structurizr-<Key>.mmd`,
sorted by key. With the c4 dir absent: fail mode errors, placeholder mode writes a placeholder note.

Helpers (exported, pure unless noted):
- `toStarlight(md, srcPath) -> {frontmatter:{title,description}, body}`. Title = first `# ` heading outside
  fences, removed from body; none -> file stem, dashes to spaces, first letter upper-cased. Description =
  first paragraph after it that is plain prose (not heading, list, table, quote, fence, HTML comment),
  links/code/emphasis stripped, whitespace collapsed, <= 200 chars; '' if none. The paragraph stays in body.
- `convertAlerts(md)`: `> [!KIND]` + following `> ` lines -> `:::note|tip|note|caution|danger\n...\n:::\n`
  for NOTE/TIP/IMPORTANT/WARNING/CAUTION. Other blockquotes and anything in fences untouched.
- `rewriteLinks(md, {srcPath, pages, repoUrl, base, root})`: `pages` = manifest array; `root` is where
  existence of non-page targets is checked. Inline links `[t](target)` and reference definitions only;
  images (`![..](..)`) untouched; fenced code untouched. Untouched targets: `scheme:` URLs, `mailto:`,
  `#anchor`, `/root-absolute`. Relative targets resolve against `dirname(srcPath)`. A target equal to a page
  `src` (checked first, no disk check) -> `${base}/${slug}/` + `#anchor`. Otherwise it must exist under
  `root` (else throw naming the target and srcPath); file -> `${repoUrl}/blob/main/<repo-path>`,
  directory -> `${repoUrl}/tree/main/<repo-path>` (no trailing slash); `#anchor` is kept.
  **Exception (orchestrator, 2026-10-18):** a target under `spec/decisions/` is never linked: the link becomes its
  plain text (or "the design record" when the text itself contains `spec/decisions`), no disk check. Decision
  records are not published and their file names must not reach the site.
- `embedC4(md, c4Dir, mode)` (also `<!-- c4:Prefix* -->`: every view whose key starts with Prefix, naturally sorted, each as `**Key**` + blank line + fence, joined by blank lines; zero matches = same missing rule with label `Prefix*`): a line that is exactly `<!-- c4:Key -->` becomes ```` ```mermaid ````, the file
  `structurizr-Key.mmd` without its trailing newline, ```` ``` ````. Missing file: throw (message has Key) in
  `fail`; in `placeholder` a blockquote containing `C4 view Key unavailable` and no mermaid fence.
- `buildSidebar(manifest) -> [{label: group, items: [{label, slug}]}]`; groups by first appearance, items
  by ascending `order` (ties keep manifest order).

## Edge model, description scrub, images (orchestrator, 2026-10-18)

gen-c4 edges: the SET is graft `imports` + `extracted` edges between two different included modules; the weight is
the count of `calls` edges (any confidence) for the same ordered pair; label `uses (≈N calls)` (weight > 0) or `uses`.
Inferred calls alone never make an edge. The edge line carries tag `Minor` (`a -> b "label" "" "Minor"`) when the
weight is below `--min-calls` (default 8); `HostComponents` has `exclude "relationship.tag==Minor"`, group views and
`VerbsmithComponents` show every edge among their elements. Component descriptions pass through exported
`scrubInternal` (removes ADR-NNNN, restact#N, #N, spec/decisions/ paths with wrapping parens or "see" clauses).
sync-content: exported `rewriteImages(md, {srcPath, base, root}) -> {md, assets}` re-points relative markdown images to
`<base>/docs-assets/<repo-relative path>` and `sync` copies them to `<public>/docs-assets/` (flag `--public`, default
`<root>/docs-site/public`; the directory is wiped and rebuilt each run, so gitignore it). A missing image is an error.

### Group views and edge lines (supersedes the group-view and edge-line wording above)
Host edge line: `r_<a>_<b> = restactd.host.<a> -> restactd.host.<b> "<label>"` plus ` "" "Minor"` when weight < `--min-calls`
(id collisions get `_2`...; lines sorted by id). Bridge edges: `verbsmith.bridge.<a> -> verbsmith.bridge.<b> "<label>"`
(+ Minor tag likewise; `VerbsmithComponents` excludes `relationship.tag==Minor`). A `Host<Group>` view includes the group's
members plus neighbours joined to a member by a non-Minor edge, and `exclude r_<a>_<b>` for each Minor edge whose endpoints are
both in the view but not both members. A group with more than 12 members splits into `<Key>1`, `<Key>2`, ... over sorted
module names in equal chunks (no plain `<Key>` then); 12 or fewer keeps `<Key>`. Pages should embed split groups with
`<!-- c4:HostSupport* -->`.

## check-public-leaks.mjs / embargo.json

`scan(text, denylist) -> [{match, index}]`: `denylist` is an array of regex source strings, compiled with
flags `gi`; results from all patterns, ordered by index. CLI `node check-public-leaks.mjs --dir DIST
[--denylist FILE]` (FILE = `{ "patterns": [...] }`, default `embargo.json` beside the script): scans
`.html .txt .xml .json` recursively; exit 0 clean, exit 1 printing `<path relative to DIST>: <match>` per
hit, exit 2 for a missing dir. `embargo.json` is provided (already written; tests pin its behaviour,
including #375, ADR-0120/0121 and any `spec/decisions/` string). "discovery" is only denied as a host (`ssh ... discovery`,
`--context discovery`, `discovery.local`).

## CI

`scripts/ci/classify-changes.sh`: `docs-site/*` (any depth) is skippable; `docs-site` alone and
`docs-sitex/...` are not. Cases are in `scripts/ci/test-classify-changes.sh`.

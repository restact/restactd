# docs-site tooling contract

Run `pnpm test` in `docs-site/` after installing dependencies. For just the
`*.test.mjs` files, run `node --test docs-site/scripts/*.test.mjs` from the
repository root. The exporter tests load the installed LikeC4 package.
The generator and sync tests use `fixtures/gen-c4/{full,minimal}` and
`fixtures/sync/`. They copy the fixtures to a temporary directory before editing.

## gen-c4.mjs

`export function generate({ root, minWeight = 35, themePath }) -> string` (LikeC4 DSL).
CLI: `node gen-c4.mjs [--root DIR] [--out FILE] [--theme FILE] [--min-weight N] [--stdout | --check]`.
`--min-weight` takes a non-negative integer. Any other flag, or a bad `--min-weight` value, is an error (exit 2). Defaults: root = repo root (two levels above the script),
theme `<root>/docs-site/src/styles/theme.css`, out `<root>/docs/architecture/c4/workspace.c4` (the committed
model; parent dirs created). `--stdout` prints instead of writing. `--check` writes nothing: it compares the
fresh output with the file at `--out`, exit 0 when equal, exit 1 naming the first differing line (or a missing
file) and `make c4-gen`, exit 2 for a missing source as usual.

`readPalette` reads thirteen `--c4-*` tokens as plain `#rrggbb` values from the theme.
A missing file or token is an error that names it (CLI exit 2). In the LikeC4 model,
`actor`, `normal`, `outside`, `accent` and `arrow` use `person-line`, `element-line`,
`external-line`, `focus-line` and `edge` respectively. LikeC4 derives the native fills
and text colors. The Mermaid exporter and Astro also use `plate`, `person`, `element`,
`external`, `focus`, `ink`, `ink-soft` and `edge-label`. Only the `restactd` system and
its `host` container carry `#Focus`. The native `#External` style has a dashed border.

The generator requires `README.md`, `host/Cargo.toml`, `host/src` and
`docs/architecture/subsystems`. A missing input raises an error that names the path.
The CLI prints it to stderr and exits 2.

Use `docs-site/c4-descriptions.json` to override the system description under `system`
or a module description under `host`, `cli` or `mcp`, keyed by module name. Module
descriptions fit on one line. The generator cuts text longer than 120 characters
at a word boundary and appends `…`.

The first line is a `//` comment identifying the generated file. The generator uses
a stable order and omits timestamps. Tests check the following structure.

- The `specification` defines the element kinds, tags, styles and deployment node kinds.
  The `model` contains elements and relationships. The `deployment` section describes
  instances, and `views` selects what each diagram shows.
- The model always includes two people, `client` and `author`. It adds `agent` when
  the client crate and its MCP bridge are present.
- The `restactd` software system takes its default description from the first prose
  paragraph of the README, skipping the title, badges and images. The generator removes
  Markdown and keeps whole sentences up to 160 characters. If the first sentence alone
  exceeds the limit, it ends with an ellipsis.
- The system contains `host`, `verbs` and `store`. The host's technology label includes
  the Wasmtime dependency version. The `jsRunner` and `pyRunner` containers come from
  `examples/js-runner` and `examples/py-runner`.
- Each external system corresponds to a repository input.

  | System | Source |
  |---|---|
  | `idp` | `host/src/oidc.rs` or `host/src/oidc/` |
  | `postgres` | `host/src/pg/` |
  | `origins` | `host/src/egress.rs` |
  | `otel` | `host/src/telemetry/` |
  | `secrets` | `docker-compose.openbao.yml` |
  | `conformance` | `conformance/Cargo.toml` |

- With `cli/Cargo.toml` present, the generator adds `cli.core` from `cli/src`, omitting
  `lib` and `testing`. It models `cli/src/mcp` separately as `mcp.bridge`, omitting the
  module root. Neither set of components uses host groups.
- The client and author call `restactd.host`. The host connects to its store, verbs,
  language runners and external systems. The conformance suite calls the host.
  The agent calls the bridge, which calls the host and uses `cli.core`. If a
  `cli.core.host` module exists, the bridge also links to it. This puts the bridge
  in the core's component view. The core itself has no direct relationship to the host.
- Each host module has a component declaration inside `host` with its name, description,
  Rust module technology and group tag, for example `#HostHttpSurface`. The generator
  uses file stems and collapses subdirectories to their module names. It skips
  `*_tests.rs`, test-only modules and the `tests/` and `bin/` directories.
- Descriptions: the first sentence of the first `//!` paragraph (wrapped lines joined), markdown-free,
  passed through exported `scrubInternal` (removes ADR numbers, issue references, `spec/decisions/` paths,
  design-document and milestone history, leading punctuation and unbalanced parentheses), or the override
  file's text. A `"` becomes `'`; a missing doc comment gives "".
- Groups: subsystem notes `docs/architecture/subsystems/<slug>.md` list files as `  - path: X` entries under
  `sources:` in the frontmatter; a `- path:` line anywhere else is body text and is ignored. Every listed path of
  every note, grouped or not, must exist: a missing one is an error naming the note and the path (exit 2). A module
  is in a group if its note lists its file, its `mod.rs`, or any path inside its dir.
  Priority (first wins) and display names: http-surface "HTTP surface", restact-execution-engine
  "Execution engine", capability-confinement "Capability confinement", executor-backends "Executor
  backends", discovery-gated-features "Discovery". Ungrouped: "Support". Groups are emitted in that order
  (Support last), only when non-empty; components sorted by name within a group. `mcp-bridge` is ignored.
- Edges: `rust-deps.mjs` scans the crate source (`scanCrate`; its tests pin the lexing and resolution rules) and
  returns, for each ordered pair of modules, a reference count (`weight`) and whether a non-test `use` links
  the pair (`declared`). The count is use-tree leaves, qualified paths and later bare uses of an imported name;
  method calls are not seen. The host maps the crate root (`lib.rs`) to the component `lib`. Both scans drop
  `bin` paths and any path with a `*_tests` or `tests` segment, at any depth. `cli/src` is scanned once, `mcp::<x>` landing on bridge component `x` and the rest on
  the client core. An arrow joins two different included modules of the same system iff the pair is `declared` or
  its weight reaches `--min-weight` (default 35). Each arrow reads `uses`. A host relationship has the form
  `restactd.host.<a> -> restactd.host.<b> "uses"` with that tag when the weight is below
  `--min-weight`. Client and bridge relationships never carry it.
- Views use `autoLayout TopBottom` or `autoLayout LeftRight`. The context and container
  views are `SystemContext` and `Containers`. The host overview, `HostComponents`,
  includes modules joined by at least one non-minor edge, falling back to `include *`
  when there are none. It excludes `#Minor` relationships.
- Each nonempty host group has a view keyed by its tag without the hash, for example
  `HostHttpSurface`, `HostExecutionEngine`, `HostCapabilityConfinement`,
  `HostExecutorBackends`, `HostDiscovery` or `HostSupport`. It shows the group's members
  and neighbors linked to a member by a non-minor edge. The view excludes minor edges
  by endpoint pair when one or both endpoints lie outside the group. A group of more
  than 12 members splits into numbered views over sorted module names. Embed all parts
  with a marker such as `<!-- c4:HostSupport* -->`.
- The bridge and client core add `BridgeComponents` and `ClientCoreComponents` when present.
- The Docker deployment uses `dockerImage` for the image and `instanceOf` for the components
  it runs. Each available Compose file (`docker-compose.postgres.yml` or
  `docker-compose.openbao.yml`) contributes a `composeStack` with one `composeService` per
  service key. The `DockerDeployment` view includes the image contents and the service
  relationships, including the two nodes that use Postgres and the shared volume that
  carries the token from the writer to the host.

## export-c4.mjs

`exportViews(workspace, out)` validates the workspace and uses LikeC4's computed views.
This includes relationships that LikeC4 lifts to a parent system. The exporter writes
one `likec4-<Key>.mmd` Mermaid flowchart per explicit view and skips the implicit index.
The Mermaid configuration sets `htmlLabels: false` so labels render as SVG text.
Keys contain only ASCII letters, digits, underscores and hyphens. The script reads
`docs/architecture/c4/` and writes to `docs-site/build/c4/` by default.

A successful export removes stale view files and leaves unrelated files in place.
A validation failure preserves the last successful export. The static site uses the
exporter's node styles and Mermaid's theme for edges and clusters. Each diagram has
at most one highlighted outline. Astro renders the SVG at build time, with a matching
standalone file for full-size viewing and download.

## sync-content.mjs

Manifest file = JSON ARRAY of `{src, slug, group, order, label}` (plus the optional `stripRefs: true`, below). `src: "generated:c4-all-views"` marks the
generated page (never read from disk; counted in the sidebar and as a link target).
CLI: `node sync-content.mjs [--root DIR] [--manifest FILE] [--out DIR] [--c4-dir DIR] [--c4-missing
fail|placeholder] [--allow-missing] [--repo-url URL] [--base PATH] [--ref REF]`. Added flag `--base` (default env
`DOCS_BASE`, else ''): URL prefix for rewritten page links, no trailing slash. Flag `--ref` (default env
`DOCS_REF`, else `REPO_BRANCH`; the flag wins, empty means the default) is the tag or branch that source links (`blob`/`tree`) point at; the `editUrl` stays on `REPO_BRANCH`. A ref must be a plausible git name: each `/`-separated part matches `[A-Za-z0-9_][A-Za-z0-9._-]*` and `..` is refused (so no empty part, no `.` part, no leading `-`, no whitespace or other characters). An empty or unset ref means `REPO_BRANCH`. A ref that fails this fails the run before any page is written, with a stderr line naming the ref. Defaults: manifest
`<root>/docs-site/content.manifest.json`, out `<root>/docs-site/src/content/docs`, c4-dir
`<root>/docs-site/build/c4`, c4-missing `fail`, repo-url `REPO_URL` from `docs-site/site.config.mjs` (the branch in links is the ref above, `REPO_BRANCH` when none is given).
Errors print to stderr and exit 1 (never 0): missing src (unless `--allow-missing`), duplicate slug (message
names it), a link to a nonexistent file (names the target), a missing C4 view in fail mode (names the key).

Pipeline per page: `stripOmitted` -> (`stripRefs`, flagged entries only) -> `toStarlight` -> `convertAlerts` -> `rewriteLinks` -> `rewriteImages` -> `embedC4`. Output `<out>/<slug>.md`:
```
---
title: "<JSON-quoted>"
description: "<JSON-quoted>"
editUrl: "<repo-url>/edit/<branch>/<src>"
sidebar:
  label: "<manifest label>"
  order: <manifest order>
---
<body>
```
`editUrl` aims the page's "Edit page" link at its source; the generated page and the stubs get `editUrl: false`.
Before writing, wipe `<out>` except top-level `index.mdx` and `404.md`. A missing src with
`--allow-missing` writes a page (title = label) whose body contains `This page is a stub`.
The generated gallery includes one heading and Mermaid fence per `likec4-<Key>.mmd`.
`orderViews` places the context and containers first, followed by the host overview
and groups, bridge, client core and deployment. `viewLabel` turns keys into readable
headings and numbers each part of a split view. If the directory is missing or has
no matching files, the default mode fails and placeholder mode writes a note.

Helpers (exported, pure unless noted):
- `toStarlight(md, srcPath) -> {frontmatter:{title,description}, body}`. Title = first `# ` heading outside
  fences, removed from body; none -> file stem, dashes to spaces, first letter upper-cased. Description =
  first paragraph after it that is plain prose (not heading, list, table, quote, fence, HTML comment),
  links/code/emphasis stripped, whitespace collapsed, <= 200 chars; '' if none. The paragraph stays in body.
- `convertAlerts(md)`: `> [!KIND]` + following `> ` lines -> `:::note|tip|note|caution|danger\n...\n:::\n`
  for NOTE/TIP/IMPORTANT/WARNING/CAUTION. Other blockquotes and anything in fences untouched.
- `rewriteLinks(md, {srcPath, pages, repoUrl, base, root, ref})`: `pages` = manifest array; `root` is where
  existence of non-page targets is checked. Inline links `[t](target)` and reference definitions only;
  images (`![..](..)`) untouched here (see `rewriteImages`); fenced code untouched; code spans are untouched
  unless they are the text of a link. Untouched targets: `scheme:` URLs, `mailto:`,
  `#anchor`, `/root-absolute`. Relative targets resolve against `dirname(srcPath)`. A target equal to a page
  `src` (checked first, no disk check) -> `${base}/${slug}/` + `#anchor`. Otherwise it must exist under
  `root` (else throw naming the target and srcPath); file -> `${repoUrl}/blob/${ref}/<repo-path>`,
  directory -> `${repoUrl}/tree/${ref}/<repo-path>` (no trailing slash; `ref` defaults to `REPO_BRANCH`, and an implausible one throws); `#anchor` is kept.
  A target under `spec/decisions/` is never linked: an inline link becomes its plain text (or "the design
  record" when the text itself contains `spec/decisions`), with no disk check; a reference-style definition
  pointing there throws. Decision records are not published and their file names must not reach the site.
- `embedC4(md, c4Dir, mode)` replaces a line containing `<!-- c4:Key -->` with the
  contents of `likec4-Key.mmd` in a Mermaid fence. It trims trailing newlines and
  preserves the diagram's boundaries, labels and styling. `<!-- c4:Prefix* -->`
  embeds every matching key in natural order, with a caption such as **Part 1 of 3** above each diagram.
  If a marker matches no file, `fail` throws an error naming the key or prefix.
  The `placeholder` mode writes a blockquote containing `C4 view Key unavailable`
  and omits the Mermaid fence.
- `buildSidebar(manifest) -> [{label: group, items: [{label, slug}]}]`; groups by first appearance, items
  by ascending `order` (ties keep manifest order).

- `stripOmitted(md, srcPath)`: removes the region between a line `<!-- site:omit -->` and a line
  `<!-- /site:omit -->`, markers included, for passages that must not be public. Markers match case-insensitively,
  with or without inner spaces, and behind blockquote prefixes (`> `). Unclosed, stray-close and nested markers
  throw; after stripping, any line outside a code fence that still mentions `site:omit` throws (fail closed).
- `stripRefs(md, srcPath)`: the transform behind the manifest flag `stripRefs: true`, set only on `CHANGELOG.md`,
  which keeps its issue numbers and decision ids as the repo's record while the site shows neither. Outside code
  spans and fences it removes a parenthesised list made only of refs (`#n`, `ADR-nnnn`), with the space before it
  (` (#522)`, ` (#558, #559)`, ` (ADR-0126)`), and a trailing `, #n` / `, ADR-nnnn` inside a parenthesis that has
  other words (`(capped at 6 MiB, ADR-0126)` -> `(capped at 6 MiB)`). Nothing else changes, and a match right after `]` (a link destination) is skipped. Fails closed: anything the
  leak scan's first four patterns (`embargo.json`, one source of truth) still match outside code throws, naming the
  file and the text, as does a list item emptied by the removal, so such prose never publishes. The transform is
  skipped for an entry without the flag.
- `rewriteImages(md, {srcPath, base, root}) -> {md, assets}` re-points relative markdown images to
  `<base>/docs-assets/<repo-relative path>`; `sync` copies them to `<public>/docs-assets/` (flag `--public`,
  default `<root>/docs-site/public`; the directory is wiped and rebuilt each run, so it is gitignored). A
  missing image is an error.

## check-public-leaks.mjs / embargo.json

`scan(text, denylist, allow = [], rel = '') -> [{match, index}]`: `denylist` is an array of regex source
strings, compiled with flags `gi`; results from all patterns, ordered by index. CLI `node check-public-leaks.mjs
--dir DIST [--denylist FILE]` (FILE = `{ "patterns": [...], "allow": [...] }`, default `embargo.json` beside the
script; any FILE may carry `allow`): scans `.html .txt .xml .json .svg .md .mmd` recursively; exit 0 clean, exit 1
printing `<path relative to DIST>: <match>` per hit, exit 2 for a missing dir or a malformed `allow`. `embargo.json`
is the embargo list (tests pin its behaviour). Every issue or PR reference is a leak, whatever the number: `#N`,
`<repo>#N` (`restactd#N`, `stackumi#N`, `PR#N`), and `issues/N` or `pull/N` in any URL. Four digit-only forms
pass because they cannot be told apart from markup: `#N` right after the `:` or `=` of a property whose name ends
in `color`, `fill`, `stroke` or `background` (optionally quoted, as in `fill="#000"` or `stroke: #666`), a six-digit color in an Expressive Code
pair such as `<span style="--0:#A3AEC6;--1:#596375">`, an HTML entity `&#N;`, and a heading anchor `#N-slug`. Any design-record id (`ADR` or
`ADRs`, an optional separator of up to three characters from space, `#`, any dash or the minus sign, then 1-4 digits) is a leak. "discovery" is only denied as a host (`ssh ... discovery`,
`--context discovery`, `discovery.local`).

`allow` entries are `{ file, text, max?, why }`. A hit is skipped only when it lies wholly inside one of the first
`max` (default all) occurrences of `text` in a file whose DIST-relative path matches `^(?:file)$` (the code adds the
anchors). `text` is an exact, case-sensitive match on the raw output, not tag-stripped, so it must fit in one
text run of the built HTML. `file`, `text` and `why` must be non-empty strings, `max` a positive integer, `file` a valid regex (else exit 2). An entry whose `text` occurs in no scanned file matching `file` is stale: exit 1 with `allow entry … matched nothing in <file>; remove it`. The shipped list is
empty; the tests exercise entries through a fixture. Known limit: an id split
by markup (`<strong>ADR</strong>-0071`) is not seen, because the scan does not strip tags.

## CI

`scripts/ci/classify-changes.sh`: `docs-site/*` (any depth) is skippable; `docs-site` alone and
`docs-sitex/...` are not. Cases are in `scripts/ci/test-classify-changes.sh`.

## Site checks

`pnpm test` in `docs-site/` runs the `node:test` files and the plain selftests: `check-images`, `check-no-innerhtml`,
`check-docs-anchors`, `rehype-base-links`, `diagram-files`. `make docs-site-check` also runs, against the real tree:
`check-images.mjs`, `check-no-innerhtml.mjs --dir docs-site`, `check-docs-anchors.mjs`, and after the build
`check-public-leaks.mjs` and `check-site-build.mjs --dist docs-site/dist --manifest docs-site/content.manifest.json
--build-log docs-site/build.log --repo-root .` (every manifest slug served, `architecture/c4-all-views` always, no
`[ERROR]` or unknown route-collision line in the log, no page rendered below 20% of its source length, `llms.txt` with a `# restactd` heading, and `llms-full.txt` and
`llms-small.txt` present). With `--repo-root`, every synced page's "Edit page" link is `${REPO_URL}/edit/${REPO_BRANCH}/<src>` to a file that exists, the generated page has none, and the home page links `docs-site/src/content/docs/index.mdx`. With or without it, no other page links an edit into `docs-site/src/content/docs/`.
`contrast.mjs` measures the theme's colour pairs (`pnpm contrast`, `--check` fails under a floor); it is a tool, not a gate.

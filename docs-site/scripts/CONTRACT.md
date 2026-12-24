# docs-site tooling contract

The `*.test.mjs` files beside this one are the source of truth; this file states the decisions they
encode. Run: `node --test docs-site/scripts/*.test.mjs` (from the worktree root). Node built-ins only.
Fixtures: `fixtures/gen-c4/{full,minimal}` (the tests copy them to a temp dir before mutating) and
`fixtures/sync/`.

## gen-c4.mjs

`export function generate({ root, minWeight = 35, themePath }) -> string` (Structurizr DSL).
CLI: `node gen-c4.mjs [--root DIR] [--out FILE] [--theme FILE] [--min-weight N] [--stdout | --check]`.
`--min-weight` takes a non-negative integer. Any other flag, or a bad `--min-weight` value, is an error (exit 2). Defaults: root = repo root (two levels above the script),
theme `<root>/docs-site/src/styles/theme.css`, out `<root>/docs/architecture/c4/workspace.dsl` (the committed
model; parent dirs created). `--stdout` prints instead of writing. `--check` writes nothing: it compares the
fresh output with the file at `--out`, exit 0 when equal, exit 1 naming the first differing line (or a missing
file) and `make c4-gen`, exit 2 for a missing source as usual.

Palette: `generate({ themePath })` reads thirteen `--c4-*` custom properties with plain `#rrggbb` values from the
theme (plate element element-line focus focus-line person person-line external external-line ink ink-soft edge
edge-label) through exported `readPalette`; a missing token or file is an error naming it (CLI exit 2). Style
rules: Person, Software System, Container, Component, Deployment Node use the element or person colours;
External and Infrastructure Node use the external colours (External also `border dashed`); the `Focus` tag
(on the `restactd` system and the `host` container only) uses the focus colours; the relationship style uses the
edge colour. The plate, ink-soft and edge-label tokens are required but carried by the page styles.

Errors: a missing required source makes `generate` throw an Error whose message contains the path; the CLI
prints it to stderr and exits 2. Required: `README.md`, `host/Cargo.toml`, `host/src`,
`docs/architecture/subsystems` (directory), and `cli/src/mcp` when `cli/src/mcp` exists. An optional `docs-site/c4-descriptions.json`
(`{ "system": text, "host": { module: text }, "mcp": { module: text } }`; `system` replaces the README-derived system description) overrides a module's description. Every module description is one line of at most 120 characters; a longer one is cut at a word with a trailing `…`.

Output: line 1 is a `//` comment containing "generated". No timestamps. Sorted and byte-stable.
Layout (tests parse this with regexes, so keep it):

- `workspace` / `!identifiers hierarchical` / `model { ... }` / `views { ... }`.
- Persons `client`, `author` (always), `agent` (iff `cli/src/mcp` exists). Line form `<id> = person ...`.
- `restactd = softwareSystem "restactd" "<desc>"`: desc = first README prose paragraph (skip H1, badge/
  image-only lines), markdown-free, whole sentences up to 160 chars (a first sentence longer than that is cut with an ellipsis). Inside it, line form
  `<id> = container ...`: `host` (tech string `Rust · Wasmtime <wasmtime dep version>`, no crate version), `verbs`, `store` (always); `jsRunner` iff `examples/js-runner`, `pyRunner` iff
  `examples/py-runner`.
- Externals `<id> = softwareSystem ...`: `idp` iff `host/src/oidc.rs` or `host/src/oidc/`; `postgres` iff
  `host/src/pg/`; `origins` iff `host/src/egress.rs`; `otel` iff `host/src/telemetry/`; `secrets` iff
  `docker-compose.openbao.yml`; `conformance` iff `conformance/Cargo.toml`.
- `mcp = softwareSystem "restact mcp"` containing `bridge = container`, iff `cli/src/mcp` exists; bridge components are
  the modules of `cli/src/mcp` (same module rule as the host, no groups).
- `cli = softwareSystem "restact client core"` containing `core = container`, iff `cli/Cargo.toml`; core components are
  the modules of `cli/src` (same module rule, no groups; `lib` and `testing` are left out).
- Relationships, after all declarations, fully qualified: `client|author -> restactd.host`,
  `restactd.host -> <ext>` for each present external, `restactd.host -> restactd.jsRunner|pyRunner`,
  `conformance -> restactd.host`, `agent -> mcp.bridge`, `mcp.bridge -> restactd.host` (the process makes the HTTP calls) and, iff cli, `mcp.bridge -> cli.core "Builds on" "Rust crate"` and `mcp.bridge -> cli.core.host "Makes its HTTP calls through" "Rust crate"` when the core has a `host` module (the second puts the bridge in the core's component view). The core is a library, so it has no edge to the host of its own.
- Host components: modules of `host/src`: each `*.rs` file (stem) or each subdirectory (collapsed to one
  module named after the dir). Excluded: `*_tests.rs`, directories `tests/` and `bin/`. Line form
  `<name> = component "<name>" "<desc>" "Rust module"` inside the `host` container, wrapped in
  `group "<Group>" { ... }`.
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
  its weight reaches `--min-weight` (default 35). Every label is plain `uses`; the weight only decides which
  host arrows are Minor. Host edge line: `r_<a>_<b> = restactd.host.<a> -> restactd.host.<b> "<label>"` (id
  collisions get `_2`...; lines sorted by id), plus ` "" "Minor"` when the weight is below `--min-weight`.
  Client-core and bridge edges (`cli.core.<a> -> cli.core.<b>`, `mcp.bridge.<a> -> mcp.bridge.<b>`) are never
  Minor, at any weight.
- Views. Header on one line ending `"<Key>" {`, the Key being the LAST quoted string on the line (so
  `deployment restactd "Docker" "DockerDeployment" {` is fine). Every view body has `autoLayout`
  (`tb` for `SystemContext` and `Containers`, else `lr`). Keys: `SystemContext`, `Containers`,
  `HostComponents` (one `include restactd.host.<mod>` per module joined by a non-Minor edge, or `include *` when there is none, and `exclude "relationship.tag==Minor"`), `Host<Group>` per non-empty group
  (`HostHttpSurface`, `HostExecutionEngine`, `HostCapabilityConfinement`, `HostExecutorBackends`,
  `HostDiscovery`, `HostSupport`), `BridgeComponents` (iff mcp; `include *`, excludes Minor), `ClientCoreComponents` (iff cli, same body), `DockerDeployment`
  (iff `Dockerfile` exists).
  A `Host<Group>` view does not use `include *`: it includes the group's members plus the neighbours joined to a
  member by a non-Minor edge, and `exclude r_<a>_<b>` for each Minor edge whose endpoints are both in the view
  but not both members. A group with more than 12 members splits into `<Key>1`, `<Key>2`, ... over sorted module
  names in equal chunks (no plain `<Key>` then); 12 or fewer keeps `<Key>`. Pages embed a split group with
  `<!-- c4:HostSupport* -->`.
- Deployment: `deploymentNode "<service>"` for each service key (two-space indent under top-level
  `services:`) of `docker-compose.postgres.yml` and `docker-compose.openbao.yml` that exist, plus a node for
  the Dockerfile image.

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
`<slug>` of the generated entry gets one section `## <Key>` + mermaid fence per `structurizr-<Key>.mmd`,
sorted by key. With the c4 dir absent: fail mode errors, placeholder mode writes a placeholder note.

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
- `embedC4(md, c4Dir, mode)` (also `<!-- c4:Prefix* -->`: every view whose key starts with Prefix, naturally sorted, each as `**Key**` + blank line + fence, joined by blank lines; zero matches = same missing rule with label `Prefix*`): a line that is exactly `<!-- c4:Key -->` becomes ```` ```mermaid ````, the file
  `structurizr-Key.mmd` without its trailing newline, ```` ``` ````. Missing file: throw (message has Key) in
  `fail`; in `placeholder` a blockquote containing `C4 view Key unavailable` and no mermaid fence.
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
`<repo>#N` (`restactd#N`, `stackumi#N`, `PR#N`), and `issues/N` or `pull/N` in any URL. Three digit-only forms
pass because they cannot be told apart from markup: `#N` right after the `:` or `=` of a property whose name ends
in `color`, `fill`, `stroke` or `background` (optionally quoted, as in `fill="#000"` or `stroke: #666`), an HTML
entity `&#N;`, and a heading anchor `#N-slug`. Any design-record id (`ADR` or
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

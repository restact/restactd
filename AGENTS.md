# AGENTS.md

**`CLAUDE.md` is this repository's authority.** It carries the toolchain gotchas, the threat model,
the frozen-contract and discovery-gating rules, the port and process cautions, and the
orchestration model. Read it first, follow it over anything below, and do not treat this file as a
summary of it — nothing in CLAUDE.md is restated here, deliberately. (`cli/CLAUDE.md` adds the
`restact mcp` bridge's own rules.)

This file exists only so non-Claude agents pick up the Graft section below.

**What Graft can and cannot see in this repo:** the graph is built by tree-sitter from
`.rs`/`.js`/`.ts`/`.py` sources only. Shell scripts (`scripts/*.sh`, `cli/scripts/mcp/*.sh` — every
black-box suite), Markdown (the ADRs in `spec/decisions/`, and `docs/`), the WIT
contract (`wit/*.wit`), the OpenAPI/x-restact schema (`openapi/`), the `Makefile` and the CI
workflows are **not parsed** — a "no hits" result over that material means *unindexed*, not
*absent*.

**Read `graft/INDEX.md`'s `## Concepts` block first for anything architectural.** Six
hand-authored concept nodes — `restact-execution-engine`, `capability-confinement`,
`executor-backends`, `discovery-gated-features`, `http-surface`, `mcp-bridge` — carry the
seams the wiring graph cannot see (the WIT import boundary into guest code, the worker-subprocess
wire, the `restact mcp` bridge's HTTP hop to the host) and cite the unindexed `.wit`/`.sh`/`.md` files by path.
`graft ask` ranks them (tagged `[concept]`); `graft grep` does not search them. Use
`callers`/`grep`/`skeleton` for symbols and call edges, the concept nodes for architecture, and
CLAUDE.md and `spec/decisions/` as the authority.

**Build the graph with `make graft-build`, never a bare `graft build`.** `graft/` is a gitignored
local cache here. The six hand-authored concept nodes are tracked in `docs/graft-concepts/`, and
`make graft-build` copies them in before it builds. They live there because a build rewrites each
node's `covers:` block. Edit a concept node in `docs/graft-concepts/`, never under `graft/`. On a
fresh checkout, run `make graft-build` once to create `graft/INDEX.md` and the cards. Queries refresh the
graph on their own after that. This overrides the "refresh the graph with `graft build`" line inside the generated section
below, which is graft's own boilerplate and cannot be edited here.

<!-- graft:start -->
## Graft — repo context graph

This repo is indexed in `graft/`: small linked markdown nodes that explain each
system and carry exact file:line spans, kept in sync with the code through git.

For ANY task here — understanding how something works, finding where code lives,
or scoping a change — get context from the graph before grepping or opening
source files. Re-ask freely (it's cheap) and reuse literal identifiers you
already have (symbol, error string, file name) as the query. New to this repo?
Run `graft map` first — a token-budgeted orientation (dir clusters, hubs,
hotspots), no LLM, no key.

- Run `graft ask "<your question>" --source` → ranked nodes with the relevant
  code spans inlined (each hit's ≤8-line crux by default; `--full` for whole
  definitions when the crux isn't enough). Match the tool to the task shape:
  for understanding or editing, the top node IS the answer — cite its
  `covers:` file:line spans and edit straight from `--source`. For
  exhaustive tasks ("every occurrence / every caller of this pattern"), ranked
  results are top-N, not complete — run `graft grep "<literal>"` instead
  (exhaustive over indexed files, grouped by enclosing symbol), falling back
  to raw `grep -rn` only for unindexed files.
- `graft skeleton <file>` → every definition's signature + span, ~10× cheaper
  than reading the file; use it to skim an API surface.
- `graft callers <symbol>` gives precomputed, exact edges — who calls this.
  Add `--direction out` for what it calls, or `--depth N` to walk
  transitively for the full blast radius. For structural questions, skip
  ranking and use this directly.
- Or browse: `graft/INDEX.md` lists every node; follow the links.
- Monorepos and folders of multiple repos rank fairly across sub-projects —
  hits carry `[scope/]` labels naming which one they're from. Narrow with
  `graft ask "<task>" --in <scope>/` once you know where you're working.

If a returned span is truncated ("+N more lines"), open the file at that exact
range before finalizing. Only open source files when a node genuinely lacks a
needed detail, and then at the exact file:line the node points to — never
re-read whole files.

After big code changes, refresh the graph with `graft build` (deterministic,
no API key, $0).
<!-- graft:end -->

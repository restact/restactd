---
status: accepted
summary: >-
  graft leaves restactd: no MCP server, skill, cache or agent instruction. The C4 component arrows
  come from an in-repo scanner of Rust module references in non-test code. An arrow needs a use
  declaration or a reference weight of at least W, and host arrows under W are minor. Group notes
  move to docs/architecture/subsystems/.
---
# ADR-0134 — Remove graft; C4 arrows come from an in-repo Rust reference scanner (restact#695)

Accepted 2026-10-28. Graft is removed from restactd and the tooling around it (restact#695). This
ADR records how the one artifact graft fed, the C4 component model, is built without it. No
feature token: the change is dev tooling and documentation only.

## Context

graft was a code-graph index for agents: an MCP server (`.mcp.json`), a skill, a `make graft-build`
cache under `graft/`, and "consult Graft first" text in `CLAUDE.md`, `AGENTS.md` and six agent
files. Three findings ended it. Its opt-out telemetry reached PostHog from MCP starts, which pass no
`DO_NOT_TRACK`. Upstream turned into a hosted product, and a version change rewrites global agent
configuration on the first MCP start. And agents barely used it: about 0.2% of code searches, 88%
of them followed by a text search anyway.

`docs-site/scripts/gen-c4.mjs` read graft's `graft/.graph/wiring.json`. An arrow between two
components was an `imports` edge; its weight was graft's call count, and an arrow under
`--min-calls` (8) was `Minor` and hidden in the host overview. graft's Rust extraction kept only
`use crate::…` imports. It dropped `super::`, crate-root items, the binary's `restactd::` paths and
inline qualified paths, but counted imports inside test modules. The result had zero arrows on
`lib`, and `wasm_exec → egress` existed only through a test-module import. The call weights matched
bare method names, so unrelated pairs scored high by name collision.

## Decisions

### D1. graft is removed completely

The MCP server, the skill, the `Bash(graft:*)` permission and footer-link setting, the mise pin and
its npm settings, the `graft-build` target, the CI install step, the ignore entries and every agent
instruction go in one change. Tooling and instructions never disagree on main. `AGENTS.md` keeps
only its pointer to `CLAUDE.md`, which Codex and Cursor read.

### D2. The scanner

`docs-site/scripts/rust-deps.mjs` is a dependency-free module imported by `gen-c4.mjs`; there is no
intermediate file. Components are unchanged. Before matching it blanks comments, string and char
literals, and drops items under an exact `#[cfg(test)]`. A reference from module A to module B is
a `use` leaf, a qualified path, or a later bare use of an imported name that resolves into B. It
resolves `crate::`, `self::`, `super::` (counting inline modules), the crate's library name from a
binary target, and a path headed by a module declared in the same file. A crate-root item resolves
through one `pub use` hop, else to `lib`. The weight of A→B is the number of such references; a
glob import counts once.

### D3. Which arrows exist and which are minor

An arrow exists when A has a non-test `use` from B, or when the weight reaches W (`--min-weight`,
default W = 35). Host arrows under W are `Minor`. Client-core and bridge arrows are never `Minor`.
W = 35 gives 19 strong host arrows. Across W from 25 to 40 the strong count runs from 23 down to 15, so W was chosen to keep the host overview between 15 and 22 strong arrows.

### D4. Group notes

The six hand-written notes move from `docs/graft-concepts/` to `docs/architecture/subsystems/`.
`gen-c4` reads only the frontmatter `sources:` paths (the slug is the filename and the display names
come from the generator's group table), and a listed path that does not exist is an error. The graft-only keys (`type`, `links`, `covers`) are dropped.

### D5. Out of scope

Putting `check-c4` into `make ci` is a separate decision (a follow-up issue), and so is adopting
Claude Code's rust-analyzer-lsp plugin. The OpenTelemetry sense of "graft" (ADR-0100,
`host/src/telemetry*`, `decide_graft`) is unrelated and unchanged.

## Alternatives considered

- **rust-analyzer SCIP index.** Exact symbol resolution, but the docs-site job would need the pinned
  Rust toolchain and a full crate analysis (build scripts, proc macros, wasmtime bindgen). It adds
  two tools to the supply chain, turns `check-c4` from under a second into minutes, and still needs
  a rule to turn symbol occurrences into module arrows. Lost: the diagram does not need call
  resolution.
- **Imports only (graft's edge set, reproduced exactly).** Arrows identical to graft's, but `lib`
  stays unconnected, `wasm_exec → egress` disappears once test code is excluded, and the weight
  still needs a source. Lost on accuracy.
- **Every reference is an arrow.** The simplest rule to state, but 345 host arrows, and the
  http-surface group view goes from 16 to 35 arrows. Lost on legibility.
- **A floor on every arrow (weight ≥ 2 or 3).** It drops one-trait imports and the `sync` helpers,
  17 to 32 real arrows. Lost.
- **A separate threshold for the bridge.** It works, but it is a second knob for 17 nodes. Never
  `Minor`, as for the core, was simpler.
- **Keep graft with telemetry forced off.** It does not address the hosted-product drift or the
  global config rewrite, and the measured usage does not justify the risk. Lost.

## Consequences

- The DSL is regenerated. Host arrows go from 131 to 157 (34 added, 8 removed); 4 arrows go from
  Minor to strong and 6 from strong to Minor, so 11 of the 19 previously strong host arrows stay
  strong (management to telemetry and management to wasm_exec were strong and are now gone) and the strong count stays 19. Client-core arrows go from 9 to 28 with none lost, and
  `lib` gains 33 arrows. The bridge has 27 arrows, all strong. The PR that lands this carries the
  before/after arrow diff.
- `make c4-gen` and `make check-c4` need only Node, with no build step. The docs-site job no longer
  installs anything from npm globally.
- The pages explain the rule as references, not calls: `docs/architecture/c4-model.md`,
  `c4-components.md` and `docs-site/scripts/CONTRACT.md`.
- Agents search with `rg` and read code; no tool sends usage data from an agent session.

## Channel reach

None. The HTTP API, the restact-mcp bridge and the published `plugins/` skills are unchanged. This
is repository tooling and informative documentation.

## Residual risk

- A dependency made only of qualified paths below W draws no arrow. Today that hides management to
  telemetry (24 references), wasm_exec to preconditions (24) and management to wasm_exec (17).
- A lexical scanner misses references in macro-generated code, `#[path]` modules, `include!` and
  non-test `cfg` items. The diagram can understate a dependency hidden that way.
- `check-c4` runs as a static gate in `make ci` and CI's required `static` job, as well as in the
  docs-site job, so a host change that moves an arrow regenerates the DSL in the same pull request.
  *Amended 2026-11-04 (Chris Byrd): check-c4 also runs in make ci (restact#700).*
- A pull request can shape code to bend the diagram. The diagram is informative and the code is
  reviewed, so nothing is gained beyond a misleading picture.

## References

restact#695; `docs-site/scripts/gen-c4.mjs`,
`docs-site/scripts/rust-deps.mjs`, `docs-site/scripts/CONTRACT.md`,
`docs/architecture/c4/workspace.dsl`, `docs/architecture/subsystems/`.

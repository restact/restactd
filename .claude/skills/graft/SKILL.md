---
name: graft
description: This repo is indexed by graft/. Use it to trace what calls a
  symbol or what a change breaks (`callers`), to find every occurrence of a
  literal (`grep`), and to read a file's API surface (`skeleton`) -- these
  measured well here. `ask` is keyword-ranked, not semantic; treat its hits as
  leads. Graft indexes .rs/.js/.ts/.py only.
---

# graft

> ## House rules for graft
>
> **Hand-applied. `graft init` and `graft upgrade` rewrite this whole file** — this block, the
> narrowed frontmatter description, the "locator, not a certification" wording, the deleted
> token-tally section, and the four §6 "Lifecycle" corrections (the "you do not need to build"
> claim, the end-of-turn-rebuild claim, the `build`/`--deep`/`check` paragraph, and the bare
> `graft build` in the stale-path bullet) all revert. Re-apply after either — this file is a
> copy of stackumi's hand-edited skill (`../stackumi/.claude/skills/graft/SKILL.md`), whose
> `docs/notes/graft-setup-2026-09.md` §3 carries the list and the reasons.
>
> 1. **`CLAUDE.md` is this repo's authority**, not this skill. Where the two differ, CLAUDE.md wins.
> 2. **Graft indexes `.rs`/`.js`/`.ts`/`.py` only.** `scripts/*.sh` (every black-box suite), every `.md`
>    (`spec/` — the Internet-Draft and the ADRs in `spec/decisions/` — and `docs/`), `wit/*.wit` (the
>    frozen contract), `openapi/` (the x-restact schema), the `Makefile` and the CI workflows are
>    **not in the graph**. "No hits" over that
>    material means *not indexed*, never *not present* — fall back to `rg -n` there (never
>    `grep -r` from the repo root), and never conclude something does not exist because graft
>    missed it.
> 3. **Read the hand-authored concept nodes first for anything architectural.** `graft/INDEX.md`'s
>    `## Concepts` block lists them: `restact-execution-engine`, `capability-confinement`,
>    `executor-backends`, `discovery-gated-features`, `http-surface`, `verbsmith-bridge`. They
>    cover the seams the wiring graph cannot see (the WIT import boundary into guest code, the
>    worker-subprocess wire, the HTTP hop from verbsmith to the host) and they cite the
>    unindexed `.wit`/`.sh`/`.md` files by path. `ask` ranks them (tagged `[concept]`); **`grep` does not
>    search them.**
> 4. **`graft build` writes `/graft/` into `.gitignore`.** Here `graft/` is a local cache,
>    gitignored entirely. The six concept nodes' source is tracked in `docs/graft-concepts/`, and
>    `make graft-build` copies them in before building. A build rewrites each node's `covers:`
>    block, so edit the `docs/graft-concepts/` copy, never the one under `graft/`. Always build
>    via `make graft-build`, never bare. On a fresh checkout, run it once to create `INDEX.md`
>    and the cards.
> 5. **Never append to a per-file card under `graft/`** (e.g. `graft/host/src/policy.md`). A
>    `## Notes` section there is silently destroyed by the next build (measured). Durable context
>    goes in a concept node (rule 3, edited in `docs/graft-concepts/`) or in `docs/`/`spec/`.

`graft/` holds a graph of this repo: small markdown nodes that each explain one
part in prose and name the exact `file:line` spans they cover, plus a wiring
graph of who-calls-what. Querying a node costs a few hundred tokens; rebuilding
that understanding by reading source costs thousands, and misses the edges.

Every command below is `$0`, needs no API key, and returns in under a second.
There are six of them. **Pick the one that fits the task, run it, act on the
answer; don't chain tools hoping for more. Most tasks need one call.**

## The tools

### 1 · `graft ask "<question>" --source`: locate + understand (the default)
Ranked retrieval over the graph, routed automatically between prose nodes and
the wiring graph, returning the top hits with exact `file:line`.
- `--source` inlines the code at each hit, the ≤8-line **crux** of each
  definition, so the result IS the code you need, no follow-up file read. Add
  `--full` only when the crux is too small to act on.
- `--in <path>` narrows to a subtree before ranking; `-n N` caps results (default 8).
- **Use it when** the question is conceptual or locational: "how does auth
  work", "where is rate-limiting handled", "what assembles the request pipeline".
- One ask usually answers. A genuinely multi-part question needs one ask per
  distinct sub-aspect, never the same question reworded. Few or weak hits mean
  switch tool (grep / skeleton / callers), don't re-ask.

### 2 · `graft grep "<pattern>"`: exhaustive find
Regex (or `--fixed` for a literal) over every indexed file, hits **grouped by
enclosing symbol** and ranked by coupling; it also reports files it couldn't read.
- **Use it when** you need every occurrence: all call sites, all uses of a
  constant, all providers. `ask` is ranked top-N and *will* miss instances;
  grep won't. One grep replaces a spray of asks.
- Search a **short symbol name or literal**, not a full guessed signature: an
  over-specific regex (`func (s *Server) GenerateHandler`) returns nothing even
  when the code is indexed. If a grep misses, **loosen it** (drop the receiver
  and signature, keep the bare name) and retry `graft grep` — do NOT switch to
  raw `grep -rn`, which is slower and unranked.
- `-i` case-insensitive; `--in <path>` scopes to a subtree. Raw `grep -rn` is
  only for files graft genuinely doesn't index (docs, configs, brand-new files).

### 3 · `graft skeleton <file>`: a file's API at a glance
Signatures-only view of one file (every function / method / type with its span)
in ~200 tokens, ~10x cheaper than reading the file.
- **Use it when** you need "what's in this file / what can I call here" before
  editing or wiring into it. One skeleton is the whole answer for a file; don't
  re-skeleton the same file, and don't skeleton every file `map` already named.

### 4 · `graft callers <symbol>`: the exact edges
Precomputed call/reference edges, not a text search. Symbol can be bare
(`Foo`), qualified (`Class.method`), or package-qualified (`pkg.Fn`).
- default `--direction in`: **who calls/references** this; run before you
  rename, delete, or change its signature.
- `--direction out`: **what this symbol itself calls/depends on** (the old `callees`).
- `--depth N`: walk transitively N hops for the **full blast radius** (the old
  `impact`); `--depth 2` is the usual "what breaks if I touch this".
- `--depth all`: the **entire connected closure** — every source reachable
  through the edges. Reach for this before a **refactor, rename, or any
  multi-file change**: it surfaces the sibling and downstream files (platform
  variants, a module you must split out) that a single-file edit would miss.

### 5 · `graft map`: orientation for an unfamiliar repo or area
A token-budgeted tour: directory clusters, per-directory hubs, and global
hotspots, straight from the wiring graph.
- **Use it when** you land in a repo cold or are asked for "the architecture".
  `map` alone is the answer: read the hub cards it names; do NOT then skeleton
  or ask your way through every subsystem it lists. `--max-dirs N` widens it.

### 6 · Lifecycle: `graft build` / `graft check`
Every tool above refreshes the graph itself before answering, so what those tools
return always describes the code as it is right now — including edits you just made
and have not committed. The per-file cards are a local, gitignored cache, so code changes owe no
card commit. Only the six concept nodes are tracked, in `docs/graft-concepts/`: when a plane or
seam they describe moves, edit the node there by hand in the same change, then `make graft-build`.

One caveat, if you `grep` the markdown under `graft/` directly: those cards are a
projection of the graph, and **nothing rebuilds them automatically here** — graft's own
end-of-turn hooks are deliberately off in this repo (stackumi's
`docs/notes/graft-setup-2026-09.md` §3 has the reasons), so a card lags from the moment you edit its source until someone runs
`make graft-build`. The tools above never lag — prefer them, and treat a card's spans as
stale if you have edited that file this turn.

`make graft-build` is the **structural** refresh and is the one you want. Bare `graft build`
is banned here (house rule 4). `graft build --deep` adds the LLM layer — **do not run it**
without asking: it deletes every top-level concept node it did not itself write, including
the copies of this repo's six hand-authored ones (`make graft-build` restores them from
`docs/graft-concepts/`). And bare `graft check` compares the wiring graph to the
code, **not** the cards to the graph — it measurably returns 0 for a stale card, and it is in
no CI tier here. Since the cards are a local cache, a stale card is fixed by
`make graft-build`, not by a commit.

## Scenarios: the shortest path through a coding task

| When you're… | Reach for | Calls |
|---|---|---|
| Onboarding / "explain this codebase" | `graft map`, then read the named hub cards | 1 |
| Understanding a flow ("how does X work") | `graft ask "<flow>" --source` | 1 |
| Finding where a change belongs | `graft ask "where is <behavior>" --source` | 1 |
| Editing a symbol you can already name | `graft grep "<symbol>"`, edit at the `file:line` (skip `ask` — you know where it is) | 1 |
| Renaming / deleting / changing a signature | `graft callers <sym> --depth 2` first | 1 |
| Refactor / multi-file change (before editing) | `graft callers <sym> --depth all` — map every connected file, don't stop at the first | 1 |
| "What does this depend on?" | `graft callers <sym> --direction out` | 1 |
| Finding every occurrence of a pattern | `graft grep "<literal>"` | 1 |
| "What's the API of this file?" | `graft skeleton <file>` | 1 |
| Debugging a failure in area X | `graft ask "<symptom>" --source`, then `callers` on the suspect | 1–2 |
| Judging a diff's risk before merge | `graft callers <changed sym> --depth 2` | 1 / symbol |
| Working inside one repo of a monorepo | add `--in <scope>/` to ask / grep / callers | n/a |

In a multi-repo workspace, graft ranks fairly so the biggest repo can't drown
the rest, and every hit carries a `[scope/]` label naming its sub-project; when
you already know where you're working, narrow with `graft ask "<task>" --in <scope>/`.

## Spend the fewest calls
- A node's `covers:` list gives exact `file:line` for every symbol -- use it to go
  straight to the right span instead of hunting. It is a **locator, not a
  certification**: this repo verifies a claim against the source that owns it
  (CLAUDE.md is the authority, and code beats any summary of it), so read the
  span before you rely on what it says.
- When the task already names the file or symbol to change, go straight there:
  `graft grep "<symbol>"` for the exact `file:line`, then edit. Reserve
  `graft ask` for when you don't yet know where the code lives — an `ask`
  round-trip is wasted on a target you can already name.
- Trust the answer and act. Reach for a second tool only when the first genuinely
  fell short: weak hits, a truncated span, or a need to be exhaustive.
- If graft names a path that isn't on disk, its index is ahead of your checkout
  (a branch switch or unpulled move). Don't read the missing file — `graft grep`
  the symbol to find where it lives now, or run `make graft-build` to refresh (never bare
  `graft build`, house rule 4).

## Output handling

**Never pipe a graft command through `head`, `tail`, or `sed -n`.** Every tool is
already capped and states what it dropped; clipping it costs you hits you asked for.

Graft's tools open with a `[graft] tokens saved ~ N` line. **Do not repeat it to the
user and do not close your reply with a savings tally** -- the house rule is no emojis
in assistant output, and the tally is noise. Ignore the line.

## When graft isn't enough
- Span truncated ("+N more lines"): open the file at that exact range.
- A node lacks a detail: ask a more specific question; only then read source at
  the exact `file:line`, never a whole file to rebuild understanding graft gives.
- You may also grep / ls / cat inside `graft/` directly (plain markdown;
  `graft/INDEX.md` indexes the nodes), but the tools above are faster and
  exhaustive where it matters, so reach for them first.

When the graft MCP server is connected, these are exposed as tools too:
`graft_find_code`, `graft_find_all`, `graft_file_api`, `graft_trace_calls` (with
`direction` / `depth`), `graft_repo_map`, `graft_check_freshness`. Use whichever surface is
available; the guidance is identical.

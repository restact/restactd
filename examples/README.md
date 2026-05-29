# Example verbs

Sample ACT verb components built with the guest SDK. Excluded from the root Cargo workspace
(built with `cargo component build`).

Planned:

- **`word-count/`** — a pure **function** (`GET /v1/docs/{id}:wordCount`). No side effects,
  cacheable. The simplest end-to-end example.
- **`summarize/`** — a side-effecting **action** (`POST /v1/docs/{id}:summarize`).
- **composition pair** — two verbs where one calls the other via `compose.invoke`, used by the
  Phase 1 spike to exercise the declared call graph, shared budget, depth/cycle limits, and
  capability attenuation.
- **`profile-interaction/`** — the flagship social-media demo: a verb the *owner* uploads that
  runs when a *visitor* interacts, demonstrating the three-party authority model
  (`spec/concepts.md` §7).

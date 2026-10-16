# REST:ACT Documentation

This directory is the practical, task-oriented documentation for working *with* and *on*
REST:ACT. It complements — but does not replace — the two canonical sources:

- **The conceptual model** lives in [`concepts.md`](https://github.com/stackumi/restact-specs/blob/main/concepts.md) (the *why*).
- **The normative wire format** lives in the Internet-Draft,
  [`draft-byrd-restact-protocol-00.md`](https://github.com/stackumi/restact-specs/blob/main/draft-byrd-restact-protocol-00.md) (the *what*).

These docs are the *how*.

## Contents

| Doc | Read it when you want to… |
|---|---|
| [Getting Started](getting-started.md) | Install the toolchain, run the host, upload and invoke your first verb. |
| [Building Applications](building-applications.md) | Build a *whole product* on the host: embed it as a library, expose your own native verbs + custom routes, and let untrusted users safely extend the experience (the embedding API, the query/binary/negotiation enablers, a worked ActivityPub example). |
| [Architecture](architecture.md) | Understand the components — repo layout, host internals, the execution and capability model, request flow. |
| [Authoring Verbs](authoring-verbs.md) | Write a verb: Rust with `cargo-component`, JavaScript / Python (server-side, no toolchain), the WIT worlds, object data, and composition. |
| [HTTP API](http-api.md) | Use the wire surface: invocation plane, management plane, the data plane (incl. binary values + object collections), discovery, errors, conditional/idempotent/async requests. |
| [Configuration](configuration.md) | Configure and secure a host: every environment variable, the security posture, production checklist. |
| [Development](development.md) | Build, run, and test the project; toolchain gotchas; conventions; how to extend it. |
| [Formal Verification](formal-verification.md) | Evaluate formally verifying the host's core security guarantees (C1/C2/C3): a 2026 research report on AI-assisted Rust verification, the host's verification surface, and a tiered feasibility read — future consideration, not started. |
| [Visual identity](design/restact-visual-identity.md) | Use the REST:ACT identity: the name, the mark and wordmark, colour, type, motion and voice, with SVG assets in `docs/images/` and a [brand board](design/restact-brand-board.html). The options that led to it are in the [exploration record](design/restact-identity-exploration.md). |
| [Dependency majors (2026-09)](dependency-majors-2026-09.md) | See which dependencies have a newer major available, what was taken or held and why, and the product-improvement opportunities the newer majors open. A point-in-time audit from the 2026-09 currency pass. |

## See also

- [`spec/decisions/`](../spec/decisions/) — Architecture Decision Records (ADRs 0001–0053).
- [GitHub issues](https://github.com/stackumi/restactd/issues) — work intentionally postponed and why; old `DEFERRED.md`/`TODO.md` rows map in [`deferred-issue-map.md`](deferred-issue-map.md).
- [`CLAUDE.md`](../CLAUDE.md) — the repo's working notes / agent guidance.
- [`plugins/`](../plugins/README.md) — AI-agent skills distilled from these docs (Claude Code
  plugin marketplace + Codex/Cursor `.agents/skills`); if you change a doc above, run
  `make plugins-check` to see whether a derived cheat-sheet needs a review.
- Component-local READMEs: [`host/`](../host/) · [`wit/`](../wit/) · [`sdk/`](../sdk/) ·
  [`examples/`](../examples/) · [`openapi/`](../openapi/) · [`conformance/`](../conformance/) ·
  [`scripts/`](../scripts/).

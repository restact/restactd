---
status: accepted
amends: [79, 108, 111, 118, 145, 191]
summary: >-
  PUT :verb/code edits the definition at the exact route (204), or creates one the caller owns when the verb is only
  inherited (201), or answers 404. An override is authorised as a creation plus read on the inherited code, keeps its
  declarations and its read and execute rules, and takes no authority. A verb with special authority is refused 409.
---
# ADR-0215 — Saving code over an inherited verb creates the caller's own definition (restactd#2340)

**Status.** Accepted. Accepted by: Christopher Byrd, 2026-12-23. · **Date:** 2026-12-22 · **Amends:** ADR-0079 (what a fresh key covers), ADR-0108 (D1, D11),
ADR-0111 (D4), ADR-0118 (D9), ADR-0145 (D3), ADR-0191 (D7) · **Feature token:** none; part of `code-management` · **Driven by:**
restactd#2340, restact/restact#344 · **Relates to:** ADR-0030, ADR-0060, ADR-0085, ADR-0155, ADR-0196, ADR-0205. The core
draft carries the rule ("Overriding an inherited verb by saving code"). No `wit/`, schema or registry change.

## Context

A verb is found by walking up the path, so `docs/42:view` may be defined at `docs/{id}:view`. A write to `docs/42:view/code` names the
exact path. If nothing is defined there, it creates a definition. The question is who may do that and what the new definition is.

The inherited verb's `write` list is the wrong authority. It lets a principal change one program, and this write leaves that program
alone (ADR-0079). Copying the inherited record whole is unsafe: it holds the owner's authority, and the new code is the caller's.

## Decisions

**D1. Three outcomes.** A definition stored at the exact route is edited (`204`). If there is none and the verb is inherited, the write
creates a local definition (`201`). Otherwise it is `404` and creates nothing. The stored record decides, read inside the verb's critical
section (ADR-0155). A stored record that did not load is `503`, never "absent".

**D2. Who may override.** Anyone who may create a verb at that route, by the checks `POST /act/modules` makes, and who may read the
inherited code. `write` on the inherited verb is not needed. A caller who may not read it gets the answer `GET …/code` gives. Governed
creation (ADR-0085) concerns objects and plays no part.

**D3. What the definition is.** The caller owns it, and only the owner may write it. It runs as its caller. It keeps the kind, limits
(within the server's ceiling), calls, `requires`, `produces`, `http` declaration, description and schemas, the `read` and `execute` rules,
in which `owner` now means the new owner, and every withheld capability. The kind and owner behind each call are recorded again. Its
history starts empty. The verb quota counts it against the caller.

**D4. What is refused.** `409` `conflict`, naming `POST /act/modules`, when the inherited verb runs as its owner, is a lifecycle hook, has
the invoker grant, verifies webhooks, is granted `event` or `llm`, or is provided by the server. Saving code cannot state these, and
dropping one in silence could break the verb or remove a check. The recorded grant counts, whether or not the code uses it.

**D5. The copy cannot carry authority.** The override's options come from a constructor of their own. Owner, `write`, run-as, invoker,
`event`, `llm` and `verify` are constants or the caller's there, never read from the inherited verb. A missed check or a concurrent
redeployment of the parent can therefore lend nothing.

**D6. The caller is its author.** An override sets the code, declaration and property writers to the caller. This replaces, for a
code write, ADR-0191 D7's rule that a code or policy write which finds no record sets none.

**D7. Data properties are not copied.** The inherited declarations still apply to the object by path. A copy would start a second shared
value and rebind its `owner` rule.

**D8. Preconditions.** `If-Match` is compared with the code a `GET` of the address returns, which for an override is the inherited code.
`If-None-Match` is `400`: create-only is `POST /act/modules`.

**D9. A policy write creates nothing.** `PUT …/policy` where no definition is stored at the exact route answers `404` and stores nothing, as `PUT …/props` does there. The detail says to define the verb at that path first. Only saving code or a deployment creates a definition, so a policy write can no longer copy the owner's authority to another path.

## Alternatives considered

- **Keep requiring `write` on the inherited verb.** An object's owner could not customise a shared verb by saving over it, which ADR-0118
  D9 allows, and the result would belong to someone who did not write it.
- **Create the definition with default options.** The new verb would lose its schemas, limits and audience without a word, and a link
  that opened would stop opening.
- **Drop special authority and warn.** A receiver would lose its signature check with only a warning.
- **Refuse every override.** One rule fewer, but each client would read the metadata and rebuild a deployment from it, badly.
- **Let the inherited owner stay the owner.** They would own, and pay quota for, code they never saw.

## Consequences

- A principal with `write` on `docs/{id}:view` who saves at `docs/42:view` now owns the result.
- An override of a public verb is public at once: visitors to that object run its owner's code with their own authority (ADR-0118 D9).
  ADR-0108's born-private rule covers deployments only. A deployment and a policy write reach the same state in two requests.
- The inherited verb's owner loses access at that path where only `owner` admitted them. A caller whom `execute` does not admit cannot
  run their own override until they set its policy.
- A later fix to the inherited verb does not reach the override, as with any local definition.
- Giving one path its own rules takes two requests: save the code there, then set the policy. A verb that D4 refuses needs one deployment that states its options again.

## Channel reach (consumer ADR-0052)

HTTP API: the `201`, `404` and `409` answers. `restact deploy --update`: says when it created a definition. `restact mcp`: a code
update can create a definition too. The `/mcp` facet: none, since it deploys nothing. `plugins/`: the management cheat-sheets.

## Residual risk

- On PostgreSQL a peer's change to the parent while the write waits for its lock is not seen. The override may keep declarations or an
  audience that are a moment old. It never keeps authority.
- The kept description and schemas are another principal's text and count as the caller's own in `ownedByCaller`.
- Under `implicit` binding any reader may override at any path, as any principal may already deploy there (ADR-0079).

## References

restactd#2340 · restact/restact#344 · core draft, "Overriding an inherited verb by saving code" · ADR-0005 · ADR-0089 · ADR-0214

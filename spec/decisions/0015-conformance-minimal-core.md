---
status: accepted
summary: >-
  Conformance is a small mandatory core plus independently advertised optional features. A client
  must not assume an unadvertised feature, and a server that cannot meet a verb's required features
  refuses it.
---
# ADR-0015 — Conformance: a minimal core + advertised optional features

## Context

Features were being marked "OPTIONAL" inline (eventing, accessors, JSON:API, non-WASM languages,
consistency level, …) with no explicit statement of what the *mandatory* core is, how a minimal
server stays minimal, or how a client learns what a given server supports. The protocol must be
implementable across a wide range — a stateless FaaS gateway, a monolithic app, a full real-time
world server — so a feature like eventing must not be required of every implementor.

## Decision

Define conformance as **a small mandatory core plus independently-advertised optional features.**

Mandatory core (every conformant server): the addressing grammar + verb invocation
(function/action semantics); capability confinement + per-invocation resource limits; the
runs-as-caller authority rule; Problem Details errors; and a discovery document that advertises
supported optional features and levels.

Everything else is OPTIONAL and independently advertised (the draft's §Conformance carries the
current list): the object **data** plane and its CRUD, verb **code management** and accepted
source languages, **composition**, **active properties**, **events/triggers/scheduling**,
**async operations**, **conditional requests** and the **consistency level**
([ADR-0013](0013-consistency-and-transactions.md)), collection conventions, and the **JSON:API**
representation.

A client MUST NOT assume an unadvertised feature. A verb MAY declare the features and minimum
consistency level it requires; a server that cannot meet them MUST refuse to deploy or invoke it
and SHOULD respond `501`. The same verb then runs unchanged on any server meeting its
requirements.

## Rationale

- Makes the "small normative core + layered conventions" philosophy concrete and testable, and lets
  a minimal/FaaS server be conformant without building eventing, transactions, accessors, etc.
- Advertisement + per-verb requirements give portability (a verb declares what it needs; a server
  declares what it offers) without forcing every server to implement everything.
- Pairs with the Executor seam (concepts §10): *where* verbs run and *which* features a host offers
  are both deployment choices the protocol accommodates.

## Consequences

- A "Conformance and Feature Discovery" section near the front of the draft; the Discovery section
  carries the advertised feature/level set; `501` denotes an unsupported optional feature.
- Future optional features slot in by adding to the advertised set, not by changing the core.

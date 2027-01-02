---
status: accepted
amends: [29, 108, 118, 155]
summary: >-
  Declarations of one data property that match at one level add up instead of the most specific replacing the others. A
  props write is refused 409 where an overlapping declaration of a higher owner covers the name, or where a shared name
  meets any other declaration. An accepted overlap is reported.
---
# ADR-0220 — Property rules of two owners add up (restactd#2477)

**Status.** Accepted. Accepted by: Christopher Byrd, 2026-12-24. · **Date:** 2026-12-24 ·
**Amends:** ADR-0029 (most specific match), ADR-0108 and ADR-0155 (the `props` lock), ADR-0118 (D8, D9, D10) · **Feature token:** none ·
**Driven by:** restactd#2477 · **Relates to:** ADR-0020, ADR-0023, ADR-0042, ADR-0089, ADR-0112, ADR-0206. No `wit/`,
x-restact schema or registry change. The Objects draft changes in its own pull request.

## Context

Definitions on different path patterns can declare the same data property for one object, for example `notes/{id}` and
`notes/7`. ADR-0029 let the most specific declaration replace the others, as it does for verbs. A declaration carries
access rules, though, and the two verbs can have different owners, so the rules need an answer to who decides.

## Decision

Property rules add up. All declarations of one name that match at the level where resolution stops apply together, whoever wrote them: every read and write list must admit the caller, one `final` is enough, and the smallest `maxBytes` applies ([ADR-0238](0238-a-declaration-limits-the-size-of-a-value.md)). `instance` beats `shared`, and `owner` then means the object's owner in every list; `inherit`, `default` and `type` come from the most specific declaration of that scope. A `props` write is refused with `409`, changing nothing, if it declares a name that an overlapping declaration of a higher owner covers, or a `shared` name that any other declaration covers. Nobody is exempt from a restriction, because every exemption we examined opened a field.

## What is in force now

The refusal at save, its lock, the reports below and adding up at run time are implemented. Resolution returns one
combined rule per property (`host/src/registry/property_rule.rs`), and every read and write of a declared property asks
it, on both executor backends.

## Details

**D1. Overlap.** Two patterns overlap when they have the same number of segments and at each position the literals are
equal or at least one is a wildcard. Declarations at different depths never apply together: resolution stops at the first
level that declares the name.

**D2. The higher owner.** The owner of a declaration is the owner of the verb that carries it, not the sender of the
write. Take the leading literal segments both patterns share and walk that path from the top. The first object that
either owner owns decides. If neither owns one there, which `implicit` binding allows, the later save is refused.
Overlapping `instance` declarations of one owner are accepted. Two verbs on exactly the same pattern still cannot
declare one name, whoever owns them (ADR-0020).

**D3. The refusal.** All refused names of a request are listed together and nothing is stored. A name whose stored entry
is unchanged is not checked again, so an older overlap does not block changes to a verb's other names. The detail names
the other verb only to a caller who may read it, and never gives the other owner, its lists or its default. It does
disclose that the name is declared. A store fault while the owners are read is `503`.

**D4. The lock.** `props` writes and deletes of a verb's `code` are serialised per number of path segments. Only
patterns of equal length can overlap, so this covers every pair, wildcards in the first segment included.
Unrelated trees of the same depth wait for each other, for the length of one write.

**D5. Reports.** An accepted save that overlaps answers `204` with the `Restact-Warning` member `property-overlap`, and
the host logs one line with the routes and names. `GET …:verb/history` lists the overlaps in `propertyOverlaps`, deeper
declarations that replace this verb's included, at most 256 of them; `propertyOverlapsTruncated` says that some were
left out. That property is readable only with `write` on the verb. `meta` cannot
hold the list, because every reader gets one body there (ADR-0206).

**D6. Owners and ties at run time.** When every matching declaration is `shared` (a native's, or older stored ones),
`owner` in each list is the owner of the verb that carries it, and the value lives on the most specific declaration's
path. Where two declarations sit on one pattern, which only natives and older stored records can have, a native outranks
an upload and then the smaller verb name supplies `default`, `inherit` and `type`, never the order of the writes, which
can differ between nodes. One verb that declares a name twice has both applied, the first one chosen on that tie.

## Alternatives considered

- **The most specific declaration wins, reported only.** The owner of an object above cannot rely on a rule they wrote.
- **The higher owner's declaration replaces the others.** It drops a restriction the other owner wrote.
- **Refuse every second declaration.** The first to save, at any level, could then keep the name from everybody else.
- **A floor such as "the owner may always write".** Every form examined opened a field that some list had closed.
- **One lock per first path segment.** It misses a pattern that begins with a wildcard.

## Consequences

- A rule meant for a set of objects belongs at the depth of those objects. A declaration at another depth does not add up
  with it, and a deeper one replaces it.
- A lower owner can stop a higher one in one case only: a `shared` declaration is refused over any existing one.
- A verb should treat a missing property as the restrictive case, since a read list can hide it.

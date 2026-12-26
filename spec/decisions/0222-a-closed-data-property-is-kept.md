---
status: accepted
amends: [30, 31, 60, 79, 87, 155, 175, 206, 217, 220]
summary: >-
  A data property that is shared or not readable by public is closed. While objects are stored that its rule may cover, a
  props write that leaves it out, a delete of the verb's code and a strict object DELETE that would remove it are refused
  409 and change nothing. The caller first declares it instance and readable by public. Write limits are not kept.
---
# ADR-0222 — A closed data property is kept while objects it may cover are stored (restactd#2677)

**Status.** Accepted. · **Amends:** ADR-0030, ADR-0031, ADR-0060, ADR-0079, ADR-0087, ADR-0155, ADR-0175, ADR-0206, ADR-0217,
ADR-0220 · **Feature token:** none, part of `data-properties` and `object-binding` · **Driven by:** restactd#2677 ·
**Relates to:** ADR-0016, ADR-0020, ADR-0208, ADR-0219. No `wit/`, x-restact schema or stored-format change. The Objects
draft and registry rows change in their own pull request.

## Context

A verb declares data properties of the objects it works on (ADR-0020), and the declaration says who may read each one. It
belongs to the verb. The values belong to the objects, which can have other owners and stay when the verb goes. A read
rule ends because someone decides that, not as a side effect of a request that is about something else.

## Decisions

**D1. Closed.** A declaration is closed when its `scope` is `shared` or its `read` list does not hold `public`. A list
left out is `[public]`, so a plain declaration is open. No other field matters.

**D2. What is refused.** While an object is stored that a closed declaration may cover (D3) and no verb that stays keeps
the rule (D4), these answer `409` and change nothing:

- `conflict`: a `PUT …:verb/props` that leaves the name out, and a `DELETE …:verb/code`;
- `object-binding`: under `strict` binding, a `DELETE` of the object, or of its path when no object is there, that would
  remove the verb. `restact_blocking_verbs` lists the verb beside those of ADR-0217.

A `props` write that keeps the name states the new rule itself and passes. An upload over the verb, a code write and a
rollback keep the declarations. An operator's reset and a restore are not asked. ADR-0220 says how
two verbs' declarations combine.

**D3. Which objects count.** The path alone decides. For `notes/{id}` every object below `notes` counts, for `notes` that
object and every one below it, and for a path that begins with `{…}`, or no path, every stored object. An object `DELETE`
counts only what is below the object. Who owns an object and whether it holds the property play no part.

**D4. A verb that keeps the rule.** An `instance` declaration is not held when a verb that stays declares the name as
`instance` with the same `read` list, on a path with as many segments that takes in every object of the first. One such
verb is enough, because declarations of one level add up (ADR-0220). Verbs that go in one `DELETE` do not keep each
other's rules. A `shared` declaration is always held, since its value is stored for its own path.

**D5. The way on.** Write the property with `scope` `instance` and `read` `["public"]`, leave the rest of the list as it
is, then repeat the request. The detail says this, and that everyone who may read an object can then read a value it
holds under that name. The `conflict` detail names up to 16 properties and counts the rest. It names no object, owner,
value or other verb. Where ADR-0220 would refuse that write, the detail does not offer it. It says that a higher owner
has to remove the overlapping rule, or give it the same `read` list where that is enough, or only that another verb's
rule overlaps. For an object `DELETE` held by two verbs whose
rules overlap it gives the order of the steps, where there is one.

**D6. Who may open a rule.** Whoever may write `props` (ADR-0060), and whoever may remove the verb. The second matters
where the `props` gate refuses: under `strict`, when the object is missing and a `DELETE` of its
path would remove the verb, its closed rules aside; for a verb whose name is reserved (ADR-0087); and for the operator at root scope (ADR-0031).
Such a write keeps every name and every other field, and needs `If-Match` with the current tag of `props`. `*` is not
enough, a stale tag is `412`, and without a tag the gate's own refusal stands. Whoever may remove the
verb in one of these cases may also `GET …:verb/props`; where the object is missing, only for a verb with a closed
declaration.

**D7. Order, lock, faults.** The `conflict` refusals come after every authority check and after `If-Match`. The object
`DELETE` is refused where ADR-0217 refuses it, before `governing-anchor`. A code delete takes the `props` lock (ADR-0220
D4), so two removals cannot each count on the other's verb. An object `DELETE` does not need it: a verb that stays and keeps
the rule has a wider path than the one that goes, so removing the wider one never counts on the narrower. A failed read in these checks is `503`
and changes nothing. One that decides whether D6 applies leaves the ordinary refusal.

**D8. Write limits are not kept.** A `write` list or `final` goes with its declaration. `write` defaults to `[owner]`, so
keeping write limits would hold almost every declaration. A verb that trusts who wrote a property declares the limit
itself.

## Alternatives considered

- **A parameter that confirms the removal, or a warning in the answer.** Scripts would always send the first. The second
  comes after the change.
- **Remove the values first, or delete them with the rule.** They are other people's data, which the caller may not
  change.
- **Keep the rule as a leftover record.** It grows without bound and occupies the name (ADR-0060 has no tombstones).
- **Mark each value closed when it is stored.** A new stored format, and a second place that says who may read.
- **Look whether an object holds the property.** Up to one read per stored object, and the answer would describe content.
- **Accept any rule that stays, whatever its list.** The readers would change without a request that says so.

## Consequences

- Removing a verb with a closed property over stored objects takes two requests, and the first one names the property.
- A rule can be held although no object holds the property, or although a verb on a shorter path has the same rule.
- Someone who may store an object below a verb's path can cost its owner that extra request. It gives them no access.
- Code deletes and `props` writes on paths with as many segments wait for each other, on all nodes, for one write.
- A `props` write needs the stored code (ADR-0016). Where that is missing, the owner uploads it again first. Where an
  upload is refused too (a reserved name, or a path that begins with `{…}` under `strict`), the rule stays until the code
  is restored.
- The server process decides, so both executors behave alike, and all three stores answer the same few lookups.

## Channel reach (consumer ADR-0052)

The HTTP API has the refusals and the opening write. `restact rm` prints the listed verbs and has no new flag. In
`restact mcp`, `delete_verb` and `delete_object` describe the opening step, which needs `RESTACT_MCP_ALLOW_VERB_ADMIN`.
The MCP facet removes no verb and no object. The plugins' data-plane, HTTP basics, publish-verbs and build-application
sheets carry the rule.

## Residual risk

- An object stored between the check and the removal is not counted.
- Two closed rules that overlap and differ can keep each other from being opened. Saves refuse such a pair (ADR-0220),
  but a native verb registered later, a changed owner above or a record stored without that check can form it. Deleting the objects stored below ends it.
- The refusal tells a caller who passed every authority check that objects are stored which the rule may cover.

## References

Objects draft, "Object Binding" and "Declared Data Properties". Code: `host/src/wasm_exec/{manage,data}.rs`,
`host/src/management.rs`. Tests: `host/src/tests/declared_read_rules_tests.rs`,
`scripts/object-binding-test.sh`, conformance `OPT/DATAPROP-KEPT-01` and `OPT/OBJBIND-KEPT-RULE`.

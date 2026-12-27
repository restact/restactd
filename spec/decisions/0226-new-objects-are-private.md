---
status: accepted
amends: [31, 62, 85, 87, 118, 158, 193, 199, 209]
summary: >-
  An object without a $policy is read, written and deleted by its owner alone; what anonymous owns stays readable by
  everyone. A folder whose $policy has inherit ["read"] lets its readers read what is below it, whoever owns that. The
  nearest object above with a $policy decides. An inherit form a host does not apply is a 400. Token object-read-inheritance.
---
# ADR-0226 — New objects are private, and a folder can hand reading down (restactd#2707, restactd#2708)

**Status.** Accepted. · **Amends:** ADR-0031, ADR-0062, ADR-0085, ADR-0087, ADR-0118, ADR-0158, ADR-0193, ADR-0199,
ADR-0209 · **Feature token:** `object-read-inheritance` · **Driven by:** restactd#2707, restactd#2708 · **Relates to:**
ADR-0027, ADR-0035, ADR-0099, ADR-0108, ADR-0159, ADR-0200, ADR-0201, ADR-0208, ADR-0224. The core draft (default, E6,
`inherit`), the Objects and Events drafts, the feature registry and the token list of the x-restact schema change with
it. No `wit/` and no stored-format change.

## Context

Most objects on a host are made by verbs, and a verb cannot write `$policy` (ADR-0062 R2). What such an object may be
used for is therefore decided by the default and by the folders above it, never by the code that made it. A default that
lets everyone read publishes the data of whoever forgets a rule, and nobody is told: not the person who stored it, not
the author of the verb. A verb itself is private when it is created (ADR-0108), so its data is held to a weaker rule
than its code.

A private default alone makes the common shared folder impossible: everyone may add an entry, each person edits their
own, and all may read. A governing anchor (`"inherit": true`, ADR-0062) does not give it either. Below an anchor the
anchor's lists decide everything, so whoever may create an entry may also overwrite everybody else's.

## Decisions

**D1. The default.** An object that stores no `$policy` has `read`, `write` and `delete` `[owner]`. One that has no
recorded owner, or that `anonymous` owns, has `read` `[public]`: anybody can be anonymous by not signing in, so a
promise that only its owner reads it would be empty. A host without authentication, seeded content and the playground
therefore keep readable objects.

**D2. A folder can hand reading down.** `$policy` accepts `"inherit": ["read"]`. For an object without a `$policy`:

1. If a marked anchor governs it, that anchor decides everything (ADR-0062).
2. Otherwise the nearest object above that stores a `$policy` is taken. When that policy has `"inherit": ["read"]`,
   whoever its `read` list admits may read the object, and so may the object's own owner when signed in. `owner` and
   `prop:` in that list mean the folder's owner and the folder's property.
3. Otherwise the default of D1 holds.

Who may write, delete or create the object, and who sets its `$policy`, do not change. What an anonymous visitor sends
into such a folder is read by the readers of the folder and nobody else.

**D3. The nearest rule decides, and the search stops there.** Where `links` hands reading down and `links/drafts` has a
`$policy` without `inherit`, what is below `links/drafts` is private to its owners. ADR-0062 skips an unmarked policy
because it would otherwise start to govern. Here an unmarked policy only closes, so stopping at it is the safe reading.
A record on the way that cannot be read, or whose `$policy` is malformed, ends the search as "cannot tell": `503` where
ADR-0062 answers it, and the row is left out of a listing.

**D4. The forms of `inherit`.** `false` states the default and is always accepted. A write is refused `400`
`invalid-input`, storing nothing, when `inherit` is

- `true` on a host without `RESTACT_POLICY_INHERITANCE`. The detail names that variable and the form `["read"]`;
- `["read"]` below a marked anchor, where it would have no effect;
- anything else. ADR-0228 adds the arrays with `"list"` in them.

A seed entry with such a policy refuses boot. A `$policy` stored before the setting was turned off keeps its marker,
which then governs nothing and hands nothing down.

**D5. A delete does not give an object new readers.** The `DELETE` of an object that stores a `$policy` is refused
`409` `governing-anchor`, removing nothing, while a stored object below it takes its `read` list from above, has it as
the nearest object above with a `$policy`, and would afterwards be read

- under the list of a folder farther up that hands reading down, or
- by everyone, because `anonymous` owns it or no owner is recorded, and the deleted policy handed reading down.

A deleted policy that hands down a list with `public` is exempt, since nobody would be new. The first case keeps
`links/drafts` from being published by its own deletion. The second keeps the messages in a contact form from being
published when the form's folder goes. Order, bound, detail and log line are those of ADR-0199 D3 and D4, and no more
authority is asked for than the `delete` list. A creation that such a delete would have to count holds the folder's lock
(ADR-0209). An ordinary creation takes no lock but its own. A `$policy` write by the folder's owner can have the same effect and is
not refused, as un-marking an anchor is not.

**D6. The ancestor guard is on with authentication.** Owning an ancestor now carries authority in every binding mode, so
a create above another principal's object is refused `409` `ancestor-claim` whenever authentication is configured
(ADR-0118 D2). The check of verb definitions stays with `strict`.

**D7. Replay stops where the readers change.** A change of the deciding folder's `$policy` or owner, or of a property its
`read` list names, moves the replay floor of every object it decides about. A deleted folder of D5 leaves a tombstone
(ADR-0158 D4, D5). The floor and the read gate use one walk.

**D8. Reading it back.** `?meta=policy` of an object whose readers come from a folder shows the folder's `read` list and
`readFrom`, the folder's path. `owner` in that list is the folder's owner. `&raw=1` shows what the object stores, as
before. `?meta=access` answers for the caller and names no folder.

**D9. `inherited`.** Where no marked anchor is above an object, the matcher `inherited` stands for the list that D2 would
hand to it. The tokens `inherited-matcher` and `object-read-inheritance` are always advertised, and neither has a
setting.

**D10. The host says what it does.** With authentication configured, one boot line states the default. A deploy that
makes a verb a lifecycle hook answers with an entry in `warnings` when an object without a `$policy` at its pattern
would not be readable by the hook's owner, since such a hook is skipped (ADR-0035).

**Where it is enforced.** In the one resolver every object gate goes through, which both executor modes run in the host
process or the worker over the same store. All three stores keep `$policy` as text and need no change. The switch of D6 reaches a worker as
`RESTACT_ANCESTRY_GUARD`; nothing else is handed over.

## What an attacker gains

- **Who controls a verb:** nothing. No capability writes `$policy`, so an object a verb makes opens and closes nothing
  below it. A verb Alice runs can copy what she may read into a folder others read, as it could into any public place.
- **Who controls a request:** creating a folder above other people's objects is refused (D6).
- **Who owns a folder that others put objects into:** they decide who reads those without a `$policy`, now and later. On a
  host with several principals somebody can take a free name near the root first and mark it. A creator who states a
  `$policy` is out of their reach, `readFrom` names the folder, and an operator creates the names near the root first.
- **Authority.** Reading is granted by the owner of the object or by the owner of a folder the creator chose, never by
  code, and a verb still reads no more than the principal it runs as.

## Alternatives considered

- **Reads stay public, and the host warns.** Whoever forgets a rule still publishes, and the operator who sees the warning
  is not the person who stores the data. Once people have stored data the default cannot be changed.
- **Governing anchors on by default.** An anchor cannot express "everyone adds, each edits their own", takes a lock on
  every creation and needs a rule on every folder before anyone writes there.
- **An operator setting for the default.** An application written on a private host would publish its data on a public one.
- **Copy the folder's rule into each new object.** A person removed from the folder would keep reading what exists.
- **A flag at deploy: what this verb creates is public.** The rule would come from the author of the code (ADR-0062 R2).
- **Reading flows down without a marker.** Opening a front page would open everything below it.
- **Every signed-in caller reads by default.** One user would still read another's data.
- **`inherit: ["read"]` stored without effect where it cannot apply.** Its author would believe that it works.

## Consequences

- A listing, `obj.query` and an event stream show less where a folder says nothing. They cannot say that something is
  hidden. The guides do.
- A hook or a subscription whose owner may not read an object is skipped for it (ADR-0035, ADR-0110). D10 warns at deploy; a
  later change is only logged.
- `PUT`, `DELETE` and a deploy on another principal's private object answer as if nothing were there.
- A value inherited from a parent needs read on the parent, so a private parent hides it (ADR-0031 §2).
- Cost: the owner's own read, a write and a creation read what they read before. A read by somebody else of an object
  without a `$policy` reads the objects above it one after another, up to the nearest `$policy`, at most 31. A listing
  remembers them for a page. Each listener of a live event who is not the owner pays the same walk twice. Not measured.

## Channel reach (consumer ADR-0052)

The HTTP API has the default, the form, `readFrom` and the refusals. `restact mcp` and `/mcp` pass policies and problem
documents through; their guides name the default. The data-plane, auth-tokens, build-application and
host-config-deploy sheets of the plugins state the default and the form.

## Residual risk

- The owner of a folder can open what others put there without telling them.
- The time an answer takes can show a caller that a folder above decided, as for an anchor (ADR-0062).
- While a folder's record cannot be read, an object below it answers `503` and so shows that something is stored there
  (ADR-0062, "Residual risk").

## References

- Objects draft, "Handing reading down"; core draft, "Authorization policy" and "Native representation"; Events draft, the
  delivery floor.
- `host/src/wasm_exec/data.rs` (the resolver), `host/src/wasm_exec/anchor_delete.rs`, `host/src/ancestry_guard.rs`.

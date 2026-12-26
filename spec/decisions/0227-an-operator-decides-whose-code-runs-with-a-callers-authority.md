---
status: accepted
amends: [139, 196]
summary: >-
  With RESTACT_TRUSTED_AUTHORS set, an uploaded verb that holds object, compose, event or llm runs as a signed-in
  principal only if that principal, or an author on the list, owns it and saved its current code. Otherwise nothing of
  it runs: 403 forbidden. Discovery leaves it out for that caller unless they own it. Unset, the rule is off.
  No feature token.
---
# ADR-0227 — An operator decides whose code runs with a caller's authority (restactd#2702)

**Status.** Accepted. ·
**Amends:** ADR-0139 (what discovery lists), ADR-0196 (which authors a lent frame runs) ·
**Feature token:** none (D8) ·
**Driven by:** https://github.com/restact/restactd/issues/2702 · **Relates to:** ADR-0044, ADR-0045, ADR-0060, ADR-0161,
ADR-0190, ADR-0193, ADR-0197, ADR-0205, ADR-0223. No `wit/`, x-restact schema, registry, draft or stored-format change.

## Context

A verb runs with its caller's authority unless it was deployed with `runs_as=owner`. Where several people deploy verbs,
a signed-in person who calls somebody else's verb lends that code what they may read and write. The caller can bound the
writes of one request with `Restact-Write-Scope` (ADR-0187), and the author can choose `runs_as=owner`. The operator, who
knows which accounts deploy the application and which only use it, needs a way to say whose code may be lent anything.

ADR-0196 and ADR-0197 answer this for authority that the trigger of a call did not bring. This record is about the
authority of whoever the verb would run as, however the call began.

## Decisions

### D1. The setting

`RESTACT_TRUSTED_AUTHORS` is a comma-separated list. An entry is `sub:<id>`, a subject whose code is trusted, or the word
`seeded` (D3). The single word `none` stands for a list that trusts nobody: each caller then runs only their own code.

Unset, this rule is off, and ADR-0196 and ADR-0197 apply as they do anyway. Any other value stops the boot with exit
code 1 and a line that names the variable: an empty value, `none` beside another entry, `sub:anonymous`, `sub:` with nothing after it, a bare name, and
matchers such as `public`, `owner`, `role:` or `group:`. So does the setting on a host with no authentication, where every
caller is anonymous and it would do nothing. A subject that contains a comma cannot be listed.

Only subjects can be listed because a record stores its author's subject and nothing else. A role copied into the record
at the save would stay there after the person lost it. A team publishes shared verbs from one account, for example
`sub:ci`.

### D2. The rule

With the setting on, every verb in a call is judged against the principal it would run as. It runs when one of these
holds:

1. It is native, it runs as its owner, or it is the root of a lifecycle hook. None of them runs an uploader's code with
   somebody else's authority.
2. The principal is anonymous. There is nothing to lend that everybody lacks. A verified webhook delivery to a verb that
   does not run as its owner is such a call (ADR-0161 D19).
3. It holds none of `object`, `compose`, `event` and `llm`, so it has nothing to use the authority with. What counts is what
   the verb was granted (ADR-0205), not what the calling verb was.
4. The principal owns it and saved its current code, with their own credential or through a delegation they gave.
5. Its owner is on the list and saved its current code with a full-authority credential, the fact ADR-0196 D3 records.
6. `seeded` is on the list, and D3 holds.

Otherwise nothing of it runs. A capability added to the host later counts under 3 as those four do, unless its own record
says why it needs no authority.

The author is the owner and the writer together. The owner alone is not enough, because a `write` share lets somebody else
replace the code (ADR-0060). The writer alone is not enough either, because for a writer who is not the owner the record
does not say whether an agent made the save. So these make a verb nobody's trusted code until its owner saves the code
again: a save by a grantee and a change of owner by an operator. A save by a trusted author's agent leaves it to that
author alone, under 4. A policy or property write saves no code and changes nothing here.

### D3. `seeded`

A verb that `anonymous` owns, and whose code no named principal has replaced, has no recorded writer. Seeds are such verbs
(ADR-0193). So is a verb that somebody deployed while the host ran without authentication, and the record cannot tell the
two apart. That is why seeded verbs are trusted by a word the operator writes and not by themselves.

### D4. Where it is asked

In the one function both executors run for every frame, after the `execute` check and the checks of ADR-0197 and
ADR-0196, and before the switch to the owner. A caller who may not run the verb gets the answer they get without the
setting, and so does a lent frame those two records refuse. The rule reads the registry's entry and the principal. It
costs no store read.

It does not matter how the call began. Functions, actions, HTTP verbs, accessors, composed calls, `/mcp` and an
embedder's own calls are judged alike. In a lent frame the principal is the lender, so below a `runs_as=owner` verb, below
a hook and in a schedule or subscription firing, the author must be the lender or on the list, as well as pass the two
checks above.

### D5. The refusal

`403` `forbidden`, with the fixed detail "a verb in this request would run with the authority of someone who did not save
its code, and this server allows that only for authors its operator trusts". It names no verb, route or person, because a
composed route is text that the calling verb chose. It is a standing rule and not an outage, so it is not a `503` and has
no `Retry-After`.

- A verb that composes a refused one gets the same code and may handle it.
- An object whose `:get` accessor is refused does not fall back to its stored data. The accessor may be there to hide part
  of it.
- An asynchronous start is answered as usual, and the operation ends with the refusal.
- A keyed synchronous action that is refused stores no result, so a retry with the same key is judged again.
- A firing records `error` with the code `forbidden`.
- A schedule or subscription whose target would be refused to its registrant is refused at the create: `403` `forbidden`,
  "the target's code was saved neither by you nor by an author this server trusts, so this registration would never fire".

### D6. What is listed

Discovery, `/openapi.json`, `list_verbs` and `shape` leave out a verb that D2 would refuse to the principal they list for,
unless that principal owns it. An owner so keeps sight of a verb that a grantee's save made unusable, and `ownedByCaller`
is `false` on it (ADR-0191). A verb that checks a webhook signature is listed as it is without the setting: a delivery runs
as `anonymous` or as the verb's owner, whatever credential came with it. A refused object delete that names a verb only
where discovery would list it (ADR-0060 D3) follows the same list.

The draft lets a server leave out a verb it refuses to the caller whatever the request. A marker on the entry would need
a schema change and tell a client nothing it can act on.

A listed verb can still fail with this refusal because of a verb it composes. Discovery judges each verb by itself.

### D7. What authors and the operator are told

A deploy answers `201` with an entry in `warnings` when the verb it stored would be refused to signed-in callers. It says
whether the verb still runs for its owner, and what to change. There is no entry for a verb of a listed author, one that
D2 never refuses, one named as a lifecycle hook, or one that checks a webhook signature.

At boot the host logs the list, the number of stored verbs that signed-in callers other than their owners are refused, and
up to 20 of their routes. A misspelled subject or a forgotten `seeded` shows there. With authentication on and the variable
unset, it logs that every author is trusted.

### D8. Backends, nodes and no token

An isolation worker gets the variable from its parent and derives the author from the same record. A process that finds a
value the boot would have refused trusts nobody. Memory, filesystem and PostgreSQL stores need no change.

The list is read at start. Every node of a deployment needs the same value, and while nodes restart one after another
they can answer differently.

There is no feature token: a client negotiates nothing, and "not listed" does not mean "not deployed" on any server
(ADR-0139 D9).

## Alternatives considered

- **Run the verb as anonymous instead of refusing.** The caller gets wrong results with no sign of it, such as an empty
  list, and what the verb creates belongs to `anonymous`. A client that wants this can send no credential.
- **Run it read-only.** What it can read is the larger part of what is lent. `Restact-Write-Scope: none` already does this.
- **Check at the deploy only.** It misses verbs already stored, code replaced later, and a list that became shorter.
- **Actions only.** A function can read all that its caller may read.
- **A choice each caller makes, in a header.** It needs a specification change and every client's help. It could exist
  beside this setting, and could only refuse more.
- **On by default.** One person sharing a verb with another is a plain use of the host, and it would stop working.
- **`503`, as in ADR-0197.** Clients would retry a rule that does not change by itself.
- **The settings there are.** Strict binding protects an owner's objects from strangers' verbs, not a caller from the
  verbs they call. A verb is private by default (ADR-0108), but whether it stays so is its author's choice.

## Consequences

- An application that one account deploys and others use answers `403` to signed-in users until that account is listed.
- A trusted owner saves the code again after a grantee's edit, an agent's edit or an operator's change of owner.
- An author who is not listed can deploy with `runs_as=owner`. The verb then has the owner's subject and no roles or groups,
  and it cannot act for each caller.
- A signed-in caller can be refused where the same request without a credential is answered.
- A library verb that another owner publishes needs that owner on the list, even where a verb names it as an exact edge.

## Channel reach (consumer ADR-0052)

The rule is in the host, below every channel. `/mcp` and the `restact mcp` bridge build their lists from discovery, so a
refused verb is absent there, and a call that names it gets the `403`. The bridge's rule for other principals' actions
(ADR-0190) is separate and unchanged.

## Residual risk

1. The rule is about authority and not about input. A verb that runs as its owner, or that holds none of the four
   capabilities, still receives what the caller sends it, and it can read the caller's roles, groups and scopes and the
   name the host shows it for the caller. The documentation says not to send secrets to a verb whose author you do not trust.
2. Listing an author trusts all of that author's code, a verb that runs text it is given or passes on any call included.
3. Code that a caller's own agent saved runs with that caller's authority.
4. `seeded` covers whatever was deployed while the host ran without authentication (D3).
5. Two identity sources that give two people the same subject make them one author, as they make them one principal
   everywhere. Reserved subject prefixes can keep the sources apart.

The rule only refuses. No setting of it gives anyone authority they lack without it.

## References

ADR-0044, ADR-0060, ADR-0139, ADR-0190, ADR-0191, ADR-0193, ADR-0196, ADR-0197, ADR-0205; restact/restact
`draft-byrd-restact-protocol-00.md`, "Discovery" and "Execution identity".

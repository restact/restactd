---
status: accepted
summary: >-
  Access is decided by lists of who is allowed, on the object, on one folder above it or on the verb. Left out on purpose:
  deny rules and exceptions, a policy language, an outside decision point, adding up the rules of several folders, groups
  inside groups and a separate group object. Rules come from the nearest place; limits add up and only take away.
---
# ADR-0224 — What the access model leaves out, and why (restactd#2697)

**Status.** Accepted. · **Amends:** none · **Feature token:** none · **Driven by:**
https://github.com/restact/restactd/issues/2697 · **Relates to:** ADR-0007, ADR-0031, ADR-0032, ADR-0042, ADR-0051,
ADR-0062, ADR-0094, ADR-0095, ADR-0112, ADR-0177, ADR-0187, ADR-0196, ADR-0197, ADR-0205, ADR-0220. No code, `wit/`,
x-restact schema or registry change.

## Context

Access to an object, a property and a verb is decided by lists of matchers. A caller whom one entry of the list matches
is admitted, and everybody else is refused. People who know other systems ask for more: a deny rule, a policy language,
a central policy service, folder rules that add up, group objects. Each of these is reasonable elsewhere. The answers
were spread over many records, and nothing said which of the missing parts are missing on purpose.

Three facts about this host weigh on every answer. The people who write rules are the same people who upload code, and
they may be hostile. Code runs with its caller's authority, and sometimes with only its owner's name. One listing may
judge up to 10,000 objects, and one live event is judged once for each listener.

## Decisions

**D1. Rules come from the nearest place and replace; limits add up and only take away.** An object's rule is its own
`$policy`, else that of the nearest folder marked `inherit`, else the default (ADR-0062), where a folder can hand its
readers down (ADR-0226). A verb is the nearest
definition up the path, with the policy it carries. What can only narrow adds up: the rules of a property (ADR-0112,
ADR-0220), the bounds of a delegated token (ADR-0109), `Restact-Write-Scope` (ADR-0187) and the grant flags along a
chain of calls (ADR-0205). Two things stand apart. `runs_as=owner` replaces whose authority the code has, and ADR-0196
and ADR-0197 fence it. `inherited` in a `read` list adds the readers from above, because the person who wrote the rule
asked for them.

**D2. No deny rule and no exception.** To keep somebody out, leave them out of the list.

- Verbs that run as their owner, hooks, schedules and subscriptions carry the owner's name and no roles or groups. A
  denial of a group could not be judged for them, so the draft makes it match all of them. One such rule would stop
  every owner-run verb, hook and schedule on the object.
- With lists that allow, a missing group or a typing mistake means less access. With a denial it means more.
- A denial by name does not stop somebody who signs out where anonymous callers are admitted, or who has a second
  account.
- A nearer rule replaces a denial in a folder above, unless denials follow a rule of their own.
- Listings, live events, replay, the read set of a deleted object and the access preview all answer "who may read
  this" (a `list` of its own asks it a second time, ADR-0228), and each would need the second half.

The draft keeps deny rules as the optional feature `policy-deny-rules`. This host does not advertise it, refuses a policy
that carries one with `400` and stores nothing.

**D3. No policy language.** The words name who, and nothing else. When, how much and under which condition belong in a
limit or in a verb. A word that needs an operator, a nested list or an order of evaluation is the sign to stop.

- A wrong word is refused when the rule is saved. In Cedar a policy that fails while it runs is skipped, a `forbid`
  included. In Rego a misspelt field is undefined and raises no error.
- A check costs the length of the list. A hostile author gets nothing to slow down.
- A list can be turned round to answer "who may read this". The warning about an accessor that is narrower than the
  read it serves (ADR-0149) and the read set a deletion event carries (ADR-0159) depend on that.
- The hard part would stay here in any case: which rule applies, who the owner is and whose authority the code has.

**D4. No outside decision point.** The host does not ask another service whether a request is allowed.

- One listing would ask up to 10,000 questions, and each live event one for each listener.
- A commit judges the rule together with the data it writes. An answer from outside is about an earlier state.
- While the service is down nothing works, reading included.
- Under process isolation a worker opens no socket for it (ADR-0177).

An operator who needs central policy puts roles, groups and claims into the token at the identity provider, and can put
a gateway that asks a policy service in front of the host. ADR-0051, ADR-0094 and ADR-0095 stay as they are.

**D5. One folder decides.** The rules of the folders above an object are not added up, and the strictest does not win.
If the strictest won, no document of a private folder could be shared with a guest. If rules added up, a document could
never be more private than its folder. With one folder "why may she read this" has one answer, and `?meta=policy` names
it. Below a folder that governs the whole subtree only that folder's owner writes a rule (ADR-0062, ADR-0200), so a
loosening is always made by the person who made the folder private.

**D6. A group is a list on the object or a claim in the token.** `group:` reads the token. `prop:<name>` reads a list that
lives on the object, or on the folder that governs it (ADR-0042). There is no group object that other objects name, no
group inside a group, and no `readers:` in an object's `$policy`.

- A list on the governing record costs no further read, cannot form a cycle, and a change to it moves the replay floor
  (ADR-0158). A group object elsewhere has none of this.
- A group object that is deleted could be created again by a stranger, who would then own the group.

**D7. Words that are not used are refused.** `authenticated`, `create`, `deny`, `except`, `members:<path>` and
`props:<name>` have no meaning here. A list or a `$policy` that holds one is refused with `400` like any other unknown
word, so a later meaning cannot change what a stored rule does. This promises none of them.

## What would reopen this

- D2: an application that must block one person from an object anybody may write directly, without a verb in front.
- D3: a condition that neither a limit nor a verb can express, asked for by more than one application.
- D4: an operator who must have central policy for single objects. The form to look at first is a check that can only
  refuse, for running a verb and for direct writes, and not for reads.
- D6: one team that is used from trees without a common folder, where no identity provider can supply a group.

## Alternatives considered

- **Deny rules that name people only.** They avoid the trap with groups, and lose to signing out, a second account and a
  nearer rule. Every place that decides would still need them.
- **Cedar beside the lists, or for the operator only.** It brings conditions and analysis tools. It also brings two
  languages for one question and rules that can fail while they run.
- **A store of relations in the style of Zanzibar.** It makes groups the centre of the model. It is a second database that
  must agree with this one, with slower modes for fresh answers.
- **Leaving the reasons in the older records.** Nobody finds them there, and each request starts the discussion again.

## Consequences

- One sentence explains a list: any entry that matches admits. A person can read a rule and say who gets in.
- "Everybody except one" needs a list or a group without that person. Blocking one member of an open audience is a
  check in the verb that serves it.
- A rule for a set of people in several unrelated trees needs `group:` from the token, or the list in each tree.
- There is no report across objects of everything one person may reach.
- A condition such as a time of day or a network address needs a verb or a gateway.

## Channel reach (consumer ADR-0052)

Every channel, with no work in any of them. The HTTP API, the `restact mcp` bridge and the plugins' skills pass the same
lists and show the same refusals.

## Residual risk

- Whoever may write a member list decides who is in it. The list needs a rule as narrow as the trust it carries.
- Groups, roles and claims are as fresh as the token. Somebody taken out of a group keeps it until the token ends.
- An embedder who wants one of the parts left out can put a gateway in front, and has to keep the two consistent.

## References

ADR-0007, ADR-0031, ADR-0032, ADR-0042, ADR-0051, ADR-0062, ADR-0094, ADR-0095, ADR-0109, ADR-0112, ADR-0158, ADR-0159,
ADR-0149, ADR-0177, ADR-0187, ADR-0196, ADR-0197, ADR-0200, ADR-0205, ADR-0220; the "Authorization and Identity" section of the core
draft and the "Prefix-inherited object policy" section of the Objects draft; Cedar's
[authorization rules](https://docs.cedarpolicy.com/auth/authorization.html).

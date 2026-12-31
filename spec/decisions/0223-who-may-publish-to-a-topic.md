---
status: accepted
amends: [31, 62, 120]
summary: >-
  An object's $policy takes an optional publish list that decides who publishes to its topic. An entry names the
  principal the verb runs as, code:owner or code:sub:<id> for who wrote its code, or, as an object, that code with a
  route, a principal or both. Without a list only the owner and the owner's code may publish, or whoever
  RESTACT_EVENT_PUBLISH_DEFAULT names. Token event-publish-policy.
---
# ADR-0223 — The owner of an object decides who publishes to its topic (restactd#2670)

**Status.** Accepted. ·
**Amends:** ADR-0031 (`$policy` takes a fourth list), ADR-0062 (what an unresolvable policy denies), ADR-0120 (the
order of checks in `publish`, residual 4) ·
**Feature token:** `event-publish-policy` (D10) ·
**Driven by:** https://github.com/restact/restactd/issues/2670 · **Relates to:** ADR-0039, ADR-0042, ADR-0110, ADR-0112,
ADR-0158, ADR-0161, ADR-0187, ADR-0193, ADR-0196, ADR-0205, ADR-0221.

## Context

The `event` grant says that a verb may publish. It does not say on which topics, so by itself it leaves the owner of an
object no way to keep somebody else's verb off the object's topic. `$publisher` (ADR-0120) tells a reader which route
sent an event, but by then the event has a place in the replay ring and has set off the subscriptions.

`write` is the wrong measure. In a chat room the people who speak are its readers. What the owner of such a room wants
to limit is usually the code: members speak through the room's `say` verb, which checks what they say, and not through a
verb of their own that skips the check. The caller does not tell the two apart, since both verbs run as the member. A
publish has two parties the server knows, the principal the frame runs as and the definition whose code makes the call,
and a useful rule can name either or both.

## Decisions

### D1. `$policy.publish`

`$policy` takes a fourth list, `publish`, beside `read`, `write` and `delete`. A publish to the object's topic is
admitted when any entry of the list admits it. The list is written, replaced and removed with the rest of `$policy`, by
whoever may set `$policy` and never by a verb.

It has 1 to 64 entries, and a value in an entry has at most 512 bytes. An empty list, a longer one and an entry of no
form below are `400` `invalid-input`, and nothing is stored. An empty list could be read as "the default" or as
"nobody", so the host takes neither.

### D2. An entry that names a principal

`public`, `owner`, `sub:`, `role:`, `group:`, `scope:`, `claim:` and `prop:` mean what they mean in `write`. They are
judged on the principal the publishing frame runs as, as `write` is for a `set-at` by the same frame: the caller, the
verb's owner under `runs_as=owner`, and the registrant for a hook, a schedule and a subscription. Every frame but the
caller's own carries a subject and no roles, groups, scopes or claims, so `group:team` does not admit a hook whose
registrant is in the team.

`prop:` compares the stored value, never one the running call has written and not stored yet. Whoever may write that
property decides who publishes, so an owner names one that only trusted people can write.

### D3. An entry that names the author of the code

`code:owner` and `code:sub:<id>` admit a publish by the verb definition whose code makes the call, when the named
subject owns that definition and wrote its current code with a full-authority credential, the fact ADR-0196 D3 records.
`code:owner` names the owner of the object, or of the anchor whose policy governs it. Whoever calls the verb does not
matter to this entry; the verb's own `execute` policy decides that.

- A composed verb is judged as itself. A stranger's verb called by the owner's verb does not match, and the owner's verb
  called by a stranger's verb does.
- Code written by a grantee or under a delegation does not match, nor does a verb whose owner an operator changed, until
  its owner writes the code again.
- A verb the anonymous principal owns has no recorded writer. It counts as written by its owner while no named principal
  has replaced its code. So `code:owner` admits seeded verbs on a seeded object (ADR-0193), and on a host without
  authentication it admits what `owner` admits, everyone. The lent-authority check of ADR-0196 is stricter: it never
  takes such a verb as its owner's.
- A native verb is host code with no writer and does not match. An embedder's native publishes as D2 allows.
- `code:` is refused `400` in `read`, `write` and `delete`, in a verb's policy and in a property ACL.

This is authority the owner attaches to code: whoever may run the verb can publish through it what they could not
publish themselves. It covers events on this one topic, and only the party that sets the policy (or, for the default,
the operator) can write it.

### D4. An entry that narrows the code

An entry can be an object. It has `code`, which is `owner` or `sub:<id>` and means what D3 says, and at least one of:

- `verb`, the route at which the definition is deployed, such as `rooms/{id}:say`;
- `principal`, an entry of D2, judged as D2 says.

It admits a publish when every member it has matches. `{"code": "sub:ops", "verb": "rooms/{id}:say"}` admits that verb
while `ops` owns it and wrote its code. `{"code": "sub:ops", "principal": "group:team"}` admits any code `ops` wrote, run
as a member of `team`.

A route names one definition. It is compared in the spelling discovery uses, so the name of a parameter does not matter,
and a definition at `rooms/42:say` is a different one. A route without `code` is refused, because a route does not say
whose code answers at it.

Any other member, a missing `code`, `code` alone, an empty value and a route with `*` are `400` `invalid-input`, and
nothing is stored. A route where nothing is deployed is accepted and matches nothing. The host does not report it,
because the answer would reveal verbs the owner may not see.

### D5. No list

Without `publish`, the list is the host's default, `["owner", "code:owner"]`: the owner of the object may publish through
any verb they run, and code the owner wrote may publish whoever runs it. Nobody else may.

An operator sets another default with `RESTACT_EVENT_PUBLISH_DEFAULT`. Its value is a comma-separated list of text
entries, or a JSON array in the form of `publish`, which can also hold an entry object or a value with a comma.
`RESTACT_EVENT_PUBLISH_DEFAULT=owner,code:owner,code:sub:ops` lets the application that `ops` deployed publish to every
object its users own, and `public` opens every topic that has no list. The value is a default and not a ceiling, so an
owner can admit more or fewer with a list. It follows the rules of D1; one that breaks them stops the boot. A worker
process gets it from its parent.

The default is looked up at each publish, so it already holds when a verb creates an object. A verb cannot write
`$policy` (ADR-0062 R2), and a list the owner adds afterwards would come too late for the first events.

### D6. The record that governs

The object's own `$policy`; without one, under `RESTACT_POLICY_INHERITANCE=1`, that of the nearest marked anchor. The
record applies whole (ADR-0062). An object with its own `$policy` and no `publish` takes the host's default and nothing
from its anchor. An anchor without `publish` hands down the default as if it stood in the anchor's record, so `owner` and
`code:owner` are the anchor's owner for everything below it, a path where nothing is stored included.

**A topic with nothing stored** follows the anchor's list, or else the default. With no anchor the path has no owner, so
`owner` and `code:owner` match nobody there, with or without authentication. A verb that needs a topic creates the object
first. A publish that another entry admits there reaches no one: nobody may subscribe to an absent object, and the replay
of one created later starts at its creation.

**An object the frame is creating** and has not stored yet belongs to the principal the frame runs as, as it does for
every other check of that frame (ADR-0112 D5). So a verb that creates an object and publishes to it in one call is not
refused. If another call stored the object first, the stored record decides.

### D7. The check

It reads the stored record at every publish, through the resolver `set-at` uses. It runs after the write scope, topic and
name are judged and before the data is looked at. ADR-0120 D3 lists the whole order. A refused publish is an error the
verb can handle. It is not charged to the invocation's event total, not buffered, retained or delivered, it fires
nothing, and its compute is charged to the call that made it.

The cost is one read of the object's attributes per publish, and the ancestor walk where inheritance is on and the object
has no `$policy`: a map lookup in memory, one state file on the filesystem, one primary-key `SELECT` on PostgreSQL, where
the publish is already a statement of its own.

### D8. What a refused publish answers

A frame whose principal may read the object gets `forbidden`, with the fixed detail "may not publish to this topic". One
that may not gets what the same publish would get at that path with nothing stored: a refusal if the record that governs
the empty path refuses it too, and `not-found` otherwise. A refusal at a path with nothing stored is `forbidden` where the
governing `read` list admits the principal and `not-found` where it does not. With no anchor that list is the default,
which admits everyone, so a hidden object and an empty path both answer `forbidden` on a host that keeps the built-in
default. The core draft hides a refused write in the same way. A policy that cannot be read or parsed is `unavailable`,
never an open topic.

### D9. Events already on their way, and other rules on events

A change to `publish` is a `$policy` change and stamps the replay floor (ADR-0158 D1). So an event a verb had buffered for
an HTTP response, or a worker had queued for its parent, is withheld if the policy changed before it was delivered, and a
subscriber that resumes gets one gap. A change to a property that only `publish` names with `prop:` is not one: it decides
the next publish and withholds nothing. An event that waits, in an HTTP verb's buffer or in a worker, for an object the
same call creates is judged again on the stored record, after the commit and before it goes out.

Under process isolation the worker decides both times, as it does for `set-at` (ADR-0118); the parent keeps the checks it
has.

The server's own events, `onCreate`, `onChange`, `onDelete`, `gap` and the `@host` topics, are not subject to the list.

The list decides what enters a topic. The read gate (ADR-0110) and an embedding application's site checks (ADR-0221)
decide what leaves an address. None stands in for another, and a refused publish never reaches the other two.

### D10. Reading it back, the token and the off switch

`?meta=policy` returns `publish` with the other lists, the host's default when none is set. The raw view returns it only
when the owner set it, so the raw record can be edited and sent back. Each entry comes back in the form it was written,
with a route in the spelling discovery uses. `?meta=access` does not change: a client does not publish.

`event-publish-policy` covers the member, the `code:` entries and the entry object. It is advertised whenever eventing is
on, with no switch of its own, and a verb can declare it in `requires`. Under `RESTACT_DISABLE_EVENTS` it is not
advertised, `publish` publishes nothing, and the list is accepted, stored and not judged; the raw view still returns it
and the effective view leaves it out. A server that lets verbs publish and does not know the member refuses a `$policy`
that carries it, so an owner is never told a topic is limited when it is not.

### D11. What an owner writes

`ops` is the subject that deploys the application, and members are its users.

| Topic | Who should publish | `publish` |
|---|---|---|
| A public room `ops` owns | the application's verbs, whoever runs them; no member's own code | `["code:owner"]` |
| The same room, one verb only | `rooms/{id}:say` | `[{"code": "owner", "verb": "rooms/{id}:say"}]` |
| A room a member built and owns | the application's verbs and that member | `["owner", "code:owner", "code:sub:ops"]` |
| An inbox `ops` owns and one member reads | the application's mail verb, not the member | `["code:owner"]` |
| A board for one team | code `ops` wrote, run as a member of the team | `[{"code": "sub:ops", "principal": "group:team"}]` |
| A member's own object | that member and their code | none |
| Any other object | the server alone | none, and its owner deploys no verb that publishes there |

`owner,code:owner,code:sub:ops` as the host's default covers every row but the second and the fifth with no list on any
object. It lets members publish from their own code in a room they own. Only the party that sets the room's policy can
rule that out, and without an anchor that is the member.

## Alternatives considered

1. **A list of verb routes.** It is the first thing an owner asks for. The host knows the route of the definition that
   runs, the one `$publisher` shows, so a verb of the same name elsewhere would not match. A route still does not say
   whose code answers at it. Anyone with a `write` grant on the verb can replace the code, and after the verb is deleted,
   whoever may deploy there takes the route over. A route is therefore accepted only inside an entry that names the
   author (D4).
2. **Principals only.** It covers an announcements topic and an inbox and cannot express the chat room: the members have
   to be on the list, and then their own verbs are too.
3. **`["owner"]`, with the room's verb deployed `runs_as=owner`.** No new entry form. The verb then holds its owner's
   authority for everything it does, which is far more than leave to publish on one topic, and it has to ask for
   `invoker` to learn who spoke.
4. **An expression language** with `all`, `any` and `not`. It covers every case and needs an evaluator, a budget for it and
   a way to show an owner what a rule means. The one combination applications ask for is some code together with a verb
   or a principal, which an object with named members says.
5. **Report or pin the route when the list is saved.** It would catch a misspelt route, and tell an owner which verbs
   exist at paths they may not look at. A pin would also break with each redeploy, where `code` follows the author.
6. **Without a list, every verb with the grant.** An application whose verbs belong to one subject and whose objects
   belong to its users works with nothing set. Every topic is then open until its owner learns of the list, and an object
   a verb creates is open from its first event. An operator who wants it sets `RESTACT_EVENT_PUBLISH_DEFAULT=public`.
7. **Without a list, whoever may read.** It keeps strangers off a private object's topic. It also ends a topic people
   write to and may not read, such as a moderators' queue, changes who publishes whenever `read` changes, and leaves the
   topic of every publicly readable object open.
8. **Without a list, whoever may write.** It names people and says nothing of the code, so it admits a stranger's verb
   that a writer runs and refuses the owner's own verb when a reader runs it.
9. **Drop a refused event and answer success.** Brokers do this where the protocol has no error to send. `publish` has
   one, and an author cannot debug an event that disappears.
10. **Check at the subscriber.** `$publisher` already allows it. It leaves the ring, the subscriptions and the
    subscribers' limits open to anyone.
11. **Decide once per connection or per call and keep the answer.** One read saved per event, and a revoked publisher
    goes on publishing until the call ends.
12. **An anchor that hands down `publish` alone**, without its `read`, `write` and `delete`. It needs a second marker, an
    ancestor walk for every publish, and an answer to who may set the marker above other people's objects. The host's
    default covers the case that is known.
13. **Let the creating verb set the list.** ADR-0062 R2 keeps verbs away from `$policy`, because the text would come from
    whatever the verb was given.

## Consequences

- A topic is closed from the moment its object exists. An owner with a credential who does nothing shares it with nobody.
- An application whose verbs and objects have different owners says so once in the operator's default, or on each object.
  An application that does neither has its events refused, and its verbs see the error.
- At a path that never holds an object nobody publishes, unless an anchor governs it or the default has an entry that
  needs no owner.
- Every owner can read the host's default through `?meta=policy`, with the subjects it names.
- Every publish costs a read.
- `code:` admits every verb its subject wrote. A verb that forwards a topic and a payload it is given is an open door for
  anyone who may run it, so an author who names themselves in `publish` checks their own relaying verbs, deploys the
  application under a subject of its own, or names the verb. Naming the verb does not help against the named verb itself.
- An entry with a route is edited on every object when the verb moves. A route that names no verb is not reported; its
  publishes are refused.
- An agent that redeploys a verb with a delegated token ends that verb's match until the owner saves the code. The
  publish is then `forbidden`, and the documentation names this cause.
- A client that rebuilds `$policy` from the members it knows drops the list, and the topic goes back to the host's
  default. A client edits the raw record.

What a stranger who may deploy verbs can try, against `["code:owner"]` and against
`[{"code": "owner", "verb": "rooms/{id}:say"}]`:

| Attempt | `code:owner` | With the verb named |
|---|---|---|
| A verb of the same name, or a definition that shadows the owner's | judged by its own owner: refused | refused |
| Taking the route after the owner's verb is deleted | the code is the stranger's: refused | refused |
| Composing the owner's verb | admitted, with whatever that verb lets a caller say | only the named verb |
| Another verb of the owner that relays what it is given | admitted | refused |
| Being composed by the owner's verb | judged as the stranger's own code: refused | refused |
| `runs_as=owner`, a hook, a schedule or a subscription of their own | the code is still theirs: refused | refused |
| Replacing the code of the owner's verb through a `write` grant | the writer is not the owner: refused | refused |
| A delegated credential for the owner | code written with it does not match: refused | refused |

## Channel reach (consumer ADR-0052)

The rule is in the host, below every channel: a verb called over HTTP, `/mcp` or the `restact mcp` bridge, or by a
firing, meets the same check. Discovery shows the token and no list. The bridge and the `restact` command pass `$policy`
and its read-back through and need no change. The playground's policy editor works on the raw record, so it keeps entries
it has no control for. The `plugins/` references list the member, its entries and the default.

## Residual risk

1. The owner's own frames are the owner. An owner who runs a stranger's verb lets it publish under `owner`, as it could
   write. `["code:owner"]` leaves it out, and `Restact-Write-Scope` bounds it for one request.
2. A host whose default holds `public` has open topics, a private object's included, until their owners set a list.
3. A subtree stream also carries the topics below the object. Those follow their own policies, unless a marked anchor
   governs them.
4. A refused publish still costs the host a read. The invocation's fuel and wall clock bound it, as they do `get-at`.
5. The check and the publish are two steps. A publish that passes just before the policy changes can be stored just after.
6. Where the host's default admits a publisher that a hidden object's own list refuses, that publisher gets success at an
   empty path and `not-found` at the object, and so learns that something is stored there. An attempt to create an object
   at the path tells it the same.
7. An object the anonymous principal owns, a seeded one for example, belongs to every caller without a credential.
   `owner` then admits any verb such a caller runs, also where [ADR-0193](0193-startup-seeding.md) D11 keeps that
   caller from writing. `["code:owner"]` keeps the topic to the seeded verbs, and a seed entry can carry the policy.

## References

ADR-0031, ADR-0062, ADR-0112, ADR-0118, ADR-0120, ADR-0158, ADR-0187, ADR-0196; restact/restact
`draft-byrd-restact-events-00.md`, "Publishing events".

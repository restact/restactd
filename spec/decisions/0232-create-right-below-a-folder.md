---
status: accepted
amends: [31, 62, 85, 111, 118, 201, 224]
summary: >-
  A folder's $policy with inherit true accepts create, who may create an object below it. Without it write decides.
  It is exact and gives no right over an object that exists. The matcher creator in write or delete of such a
  policy is the owner of the object written or deleted; owner stays the folder's. It gives no right to set $policy or
  bind a verb. Tokens object-create-policy, creator-matcher.
---
# ADR-0232: Who may create below a folder, and what a creator may do afterwards (restactd#2906)

**Status.** Accepted. · **Amends:** ADR-0031, ADR-0062, ADR-0085, ADR-0111, ADR-0118, ADR-0201, ADR-0224 · **Feature
tokens:** `object-create-policy`, `creator-matcher` · **Driven by:** restactd#2906 · **Relates to:** ADR-0030, ADR-0044,
ADR-0046, ADR-0087, ADR-0112, ADR-0193, ADR-0226, ADR-0227, ADR-0228. The core draft (matcher table, a reserved name),
the Objects draft, the feature registry and the token list of the x-restact schema change with it. No `wit/` and no
stored-format change.

## Context

A board of a forum is a folder. Members add posts, each member edits their own posts, moderators edit and remove any
post, and only they and the owner of the board change the board. A governing anchor (`"inherit": true`, ADR-0062) fits otherwise: one record holds
the rule, and taking a name out of it takes the right away everywhere below. But its `write` list decides three things
at once: who creates below the folder, who changes what is below it, and who changes the folder. Whoever may post may
overwrite every post and the board.

Each way around this loses something.

- `write: ["owner"]` with a posting verb that runs as its owner: the owner of that verb owns every post. Who wrote it is
  only what the verb says, and the author has no right to it.
- A folder that hands reading down (`inherit: ["read"]`, ADR-0226): each post belongs to its author, and no moderator can
  edit or remove one. Everybody who may create objects on the host can post.
- A `$policy` on every post: only the folder's owner may set it (ADR-0062), so each post needs a second request by another
  person, and the lists of every post must be changed when the moderators change.

## Decisions

**D1. The member `create`.** A `$policy` with `inherit: true` accepts `create`: 1 to 64 matchers with the rules of `write`
(ADR-0031). `owner` and `prop:` in it mean the folder's owner and the folder's property. It takes neither `inherited`,
`readers:` nor `creator`. In a `$policy` without `inherit: true` it is refused `400` `invalid-input`, since it would
decide nothing and its writer would believe otherwise.

**D2. It decides a creation alone.** Where the nearest marked anchor strictly above a path has a `create` list, that list
says who may create an object at the path, at any depth, and `write` does not. It is exact, as `list` is (ADR-0228): a
folder's owner it leaves out creates nothing below. A policy without `create` leaves the decision to `write`.

**D3. What a creation is.** A write at a path where nothing is stored when the write is stored. What commits with it is part
of it: the whole body of a `PUT`, and all writes of an invocation that commit together (ADR-0046). Everything later is a
change and needs `write` or `delete`. A stored object with neither `$owner` nor `$policy` exists, so `write` decides about it
and `create` does not.

**D4. The server's own writes.** The startup seeder and host-managed rows ask `write` and not `create`, as they are exempt
from the operator's list of creators (ADR-0085 D8). Otherwise a narrow `create` would refuse a boot or stop an llm budget.

**D5. The answer.** As for any refused creation below an anchor: `404` to a caller the anchor does not let read, else `403`
`forbidden`. The text names the anchor and no list.

**D6. The matcher `creator`.** In `write` and `delete` of a `$policy` with `inherit: true`, `creator` admits the recorded owner
of the object that is written or deleted. `owner` stays the folder's owner. On the folder itself both are the same person. It
never admits an anonymous caller, and it admits nobody to an object whose `$owner` is missing or malformed. It follows an
operator's reown (ADR-0111). Everywhere else it is a `400`: in a `$policy` without `inherit: true` and in a property's own
lists `owner` already says it (ADR-0112 D5), and in `read`, `list`, `create` and `publish` it has no meaning. One found there
in stored data admits nobody.

The policy of the board is then:

```json
{"$policy":{"inherit":true,
  "read":["role:member"],
  "create":["role:member"],
  "write":["owner","role:moderator","creator"],
  "delete":["owner","role:moderator","creator"]}}
```

| | member | author of the post | moderator | owner of the board |
|---|---|---|---|---|
| add a post | yes | yes | if also a member | if also a member |
| change or remove the post | no | yes | yes | yes |
| change the board | no | no | yes | yes |
| set a `$policy` on the board or a post | no | no | no | yes |

**D7. A right over data, not over code.** Under `strict` binding (ADR-0030) the owner of an object who may write it may bind a verb to it,
and that verb runs for everyone who opens the object or an object below it, with their authority. `creator` does not
count there: for defining, replacing or removing a verb, and for the verbs a `DELETE` would remove with the object, the
`write` list is read without it. An author therefore cannot put a `get` accessor on a post and wait for a moderator.

**D8. The policy stays with the folder's owner.** Neither word lets anybody set a `$policy` below the anchor, in the creating
write or later (ADR-0062). An author cannot shut a moderator out. The folder's owner ends the right of all creators by
taking `creator` out.

**D9. Who the creator is.** The principal of the frame that writes. A verb that runs as its caller makes the caller the
creator. A `runs_as=owner` verb makes its owner the creator, as it makes it the owner (ADR-0044). A hook, a schedule and a
`runs_as=owner` frame hold a subject and no role, so a `role:` entry of `create` does not admit them. A delegated write is
judged as the person it acts for, within the grant.

**D10. Reading it back.** `?meta=policy` shows `create` when the policy that applies has one, and `creator` as the word.
`?meta=access` counts `creator` in `write` and `delete` and says nothing about creating (ADR-0201 D7).

**D11. Secrets.** The `$policy` of a secret takes neither word, and it is always the secret's own. Below an anchor only the
anchor's owner creates a secret (ADR-0087), and `create` must admit that owner too.

**D12. Tokens and the switch.** Both tokens are advertised where `object-policy-inheritance` is, under
`RESTACT_POLICY_INHERITANCE`. There is no other setting. A host without them refuses the member and the word with `400`. A
`$policy` stored before the switch was turned off keeps both, and they decide nothing below it.

**Where it is enforced.** `create` in the one creation gate that every creating write passes, at the call and again under the
object's lock at the commit. `creator` in the one place that answers write and delete for a resolved policy. Both executor
modes run both over the same store, and all three stores keep `$policy` as text.

## What an attacker gains

- **Who may only create:** new objects at free paths below the folder, with content of their choice, as anyone on
  `write` may in a folder without `create`. No change to any object that exists, not even to their own unless `creator` is listed. They can take a
  path that another member was expected to use. They learn that a path is taken, as in any namespace.
- **Who creates and is `creator`:** the change and the removal of their own objects. A verb they call can do the same with
  their authority, and `Restact-Write-Scope` bounds it (ADR-0187).
- **Who controls a verb:** nothing new. It creates only where its principal may, and no capability writes `$policy`.
- **Who controls an object's value:** nothing. `creator` reads `$owner`, which no write changes (ADR-0111).
- **Who is not signed in:** a `create` list with `public` lets a public action create objects that `anonymous` owns. `creator`
  admits nobody to them. The data plane still answers `401`.

## Alternatives considered

- **`owner` means the object's owner once `create` is present.** One member would change the meaning of two other lists, and
  the folder's owner would need another name to keep authority.
- **Creators may always change what they made.** This is the owner override that ADR-0062 rejects. A locked board and a
  drop box that keeps what was handed in could not be said.
- **`create` adds to `write`.** "Moderators may edit, but only the editor in chief may add" could not be said. With an exact list
  both can.
- **The creating write may carry a `$policy`.** An author could shut out the moderators (ADR-0085).
- **`inherit: ["read","write","delete"]`.** Hands the folder's lists down beside each object's owner. A creator who states a
  `$policy` leaves the folder's reach, and the rule on deleting such a folder would have to count writers as it counts
  readers (ADR-0226 D5).
- **Copying the folder's lists into each new object.** Taking a moderator off the folder would leave them on every post.
- **`creator` counts only while `create` still admits the person.** Closing a board to new posts would freeze every post on it,
  and the answer to a write would depend on two lists.
- **`creator` in `read`,** for a drop box whose sender may look at what was sent. It touches every place that decides
  reading, listing, streams and replay. It can be added later under its own token, since the word is a `400` there.
- **A second consent source (restact#389):** the owners of the objects below a free path let somebody create there. It is a
  different question, and `ancestor-claim` keeps the answer safe (ADR-0118).
- **One token for both.** A server can offer either half alone, and a client checks for the word it sends.

## Consequences

- A forum, a ticket queue and a shared calendar need one policy and no posting verb. `create` alone gives a box in which
  each entry is final for its sender.
- The word `owner` in a folder's list has a neighbour that looks like it. The refusal of `creator` in a policy without
  `inherit: true` says to write `owner`.
- An owner can lock itself out of creating. It can always write the policy again (ADR-0031).
- `write` still decides about the folder and about what is below it, so whoever moderates posts may change the board.
  Keep what moderators must not change in an object beside the board.
- At the default consistency each `set-at` of a plain verb is stored by itself. A caller on `create` who is not on `write`
  then gets `403` at the second `set-at`, and the object stays with one property. Name `creator` in `write`, write
  through the bound object, use an HTTP verb or a `PUT`, or run the host at `atomic-invocation`.

## Channel reach (consumer ADR-0052)

HTTP API: a member and a word of `$policy`, and who gets `403`. `/mcp` and `restact mcp`: their object and policy tools pass
`$policy` through, so nothing changes there. `plugins/`: the sheets on policy matchers, discovery and objects. No verb
interface and no SDK change.

## Residual risk

- **Planting.** Everybody on `create` can take names below the folder and block a creation above them (ADR-0118 H3). Keep
  the list narrow and the names unguessable. An object quota, where the operator sets one, counts per owner.
- **A member who has left** keeps their own posts while `creator` is listed. Refuse the subject (ADR-0225), take the word
  out, or delete the posts.
- **Replies below a deleted post.** When a reply of somebody else lies below the path, the post cannot be made again there
  (`409` `ancestor-claim`). Keep replies beside the posts.

## References

- restactd#2906, restact#389
- ADR-0062 (governing anchors), ADR-0085 (governed creation), ADR-0118 (ancestor claims), ADR-0201 (own access),
  ADR-0226 and ADR-0228 (the model for a new member)

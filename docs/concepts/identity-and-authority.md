# Identity and authority

A verb's `execute` policy decides **who can call it**. Its `runs_as` setting decides
**whose permissions it uses** once the call starts. These are separate decisions. For example,
`exec=public` lets anyone invoke a new verb and leaves it running as the caller by default.

## Principals

A principal is the identity the host uses for access checks. A named principal has a subject
and may also have roles, scopes, groups and claims. The host checks the configured identity
sources in order, starting with a trusted proxy header, then OIDC, then HS256. Either of the
first two can work without an HS256 secret. A request with no credentials is anonymous.
See [Add authentication](../guides/authentication.md).

With no authentication configured, every request is the `anonymous` principal. That is meant for local development on loopback. The subject name `anonymous` is reserved, and a credential that claims it is refused.

## Run as the caller

By default, a verb acts as the principal that called it. If Alice can read a book and Bob
cannot, the same function can return that book to Alice and omit it for Bob. The host checks
the verb's capabilities and the target's access policy on each operation. See
[one verb, two callers](../guides/caller-walkthrough.md) for a working example.

A composed verb inherits the current principal by default. Each verb in the chain has its own
grants and declared calls. For ordinary invocations, the whole call tree counts against
the original caller's quota. Verified webhook deliveries count against the verb owner's
separate webhook account.

### Running as the owner

With `runs_as=owner`, the host first checks that the calling principal may execute the verb.
It then switches to the verb owner's subject, without the owner's roles, groups, scopes or
token claims. A carefully limited action can therefore let Bob request a specific change to
Alice's book without giving Bob general write access. Review the action's inputs and
`execute` policy before sharing it. A request with a
[write scope](../http-api.md#write-scope-invocation-write-scope) cannot enter another owner's
`runs_as=owner` verb.

Lifecycle hooks run as the principal who deployed the hook. Schedules and subscriptions
start calls as the principal who registered them.

An operator can [refuse a principal](../operate/storage.md#refuse-a-subject). From then on
nothing starts as that principal: its schedules, subscriptions and hooks stand still, and a
call that reaches one of its `runs_as=owner` verbs gets `503`.

### Lent authority

When Alice's `runs_as=owner` action calls a helper, the helper normally inherits
Alice's permissions. This is **lent authority**. The same rule covers calls made
by a lifecycle hook, and both the target of a schedule or subscription and the
calls it makes. A switch to the anonymous principal lends no authority.

After checking `execute`, the host asks two more questions before an uploaded
verb can use lent authority.

- **Who wrote the current code?** The verb's owner must have saved it with
  their own full credential. If someone else saved it, even with a write share,
  or there's no recorded writer, the host returns `503` `unavailable`. This also
  rules out an anonymous seeded verb running with Alice's permissions. If the
  owner used a delegated token, the host returns `403` `delegation-bound`.
- **Who owns the verb?** In Alice's example, the helper must belong to Alice
  or to the owner recorded for that exact route when the calling verb's owner
  last saved it. A `*:name` pattern and a route with no matching verb at save
  time record no owner, so they can reach only Alice's own helpers. If another
  principal adds a more specific definition that redirects an exact call to
  an unapproved owner, the host returns `503` `unavailable`. A schedule or
  subscription records its target's owner when the registration is created.

A refused verb never starts or incurs a charge. Every caller gets the same
refusal, including the owner. These checks exempt native verbs and direct calls
running as the caller. A verb with `runs_as=owner` switches to its own owner
and lends that owner's authority to its helpers.

The refusal doesn't name the verb. Check the verbs the request reaches.
On a verb you own, `ownedByCaller: false` in discovery or an unexpected
`deployedBy` or `deployedVia` in its history can help you locate the change.
These clues can miss an ownership transfer back to the writer or an agent
saving the same bytes again.

**Check the owner of every exact route before you save.** Saving records
the owner each route reaches now. If another principal added a more specific
verb that shadows the one you intended, change the route. Saving the caller
with the shadow in its `calls` would lend that principal your authority.

To approve replacement code, review and save it with your own full credential.
If the affected verb is unclear, repeat this for each verb you own in the chain.
To approve a new target owner, name the exact route in the calling verb's
`calls` and save it again, or recreate the schedule or subscription. Editing
policy or properties or transferring ownership cannot clear a refusal.
See [composing under lent authority](../authoring-verbs.md#composing-under-lent-authority)
and the [HTTP refusal rules](../http-api.md#lent-authority).

### Trusted authors

A verb that runs as its caller can use the caller's permissions. On a host where several people deploy verbs, an operator can limit whose code gets them. `RESTACT_TRUSTED_AUTHORS=sub:ci,seeded` trusts the account `ci` and the seeded verbs. When Alice calls a verb that would run with her permissions, it runs only if:

- she owns it and saved its current code, herself or through her agent;
- an account on the list owns it and saved its current code with its own full credential;
- it is a seeded verb and `seeded` is on the list; or
- it holds none of `object`, `compose`, `event` and `llm`.

If none of these conditions holds, the host returns `403` before the verb starts, even when another verb calls it. Alice won't see that verb in discovery. Native verbs, verbs that run as their owner, the root of a lifecycle hook and calls without a credential are not affected. Below a verb that runs as its owner, a hook or a firing, the author must be the person whose authority is lent or on the list, and the [lent authority](#lent-authority) checks apply too.

When someone else edits a trusted author's verb, or an operator moves it to a new owner, its owner saves the code again to make it available to others.

The server trusts all code from a listed account. A verb from an untrusted author that passes these checks still receives the input you supply. Keep secrets out of that input.

### What a verb can learn

The `identity` interface describes the principal the verb runs as. In an owner-run verb,
`subject()` identifies the owner. A verb deployed with `invoker=1` can also read the original
caller's identifier with `invoker()`. That works only if every verb on the way belongs to the caller, to the
owner of the verb it calls, or to an account in that verb's `invokerVia`, and runs code its owner saved; otherwise
the verb that asks ends with `403` ([Who started the call](../authoring-verbs.md#who-started-the-call)). By default both identifiers are **pairwise**. Each is
stable for one user and one verb owner, and differs across owners. `subject-kind()` reports
`pairwise` or `real`. On a pairwise host, `claim()` returns only claims the operator lists and
`actor()` reports `delegated` when a delegation bounds the call.

A `prop:` matcher needs the real subject. Use `set-subject` to record it. On a pairwise host,
calls outside the owner's own chain require the `identity:disclose` scope on a non-delegated
credential. See [Reading the caller](../authoring-verbs.md#reading-the-caller-identity) for
the exact rule and examples.

## Policies and matchers

[Access control](access-control.md) shows the whole model on one page, with recipes. This section has the matchers and the details.

Verbs, individual object properties and whole objects each carry an access policy. A policy maps actions to lists of matchers. A verb policy takes `owner`, `read`, `execute` and `write`, and `invokerVia`, which admits nobody (see [What a verb can learn](#what-a-verb-can-learn)); managing a verb is always owner-only. An object `$policy` takes `read`, `write`, `delete` and `publish`, and optionally [`list`](#who-finds-an-object), [`inherit`](#share-what-is-below-a-folder) and [`create`](#who-may-create-below-a-folder). A request is allowed if any matcher in the list admits the principal.

| Matcher | Admits |
|---|---|
| `public` | everyone, including anonymous callers |
| `owner` | the object's or verb's owner |
| `sub:<id>` | one subject |
| `role:<r>` | principals holding a role |
| `group:<g>` | principals in a group |
| `scope:<s>` | principals whose token carries an OAuth scope |
| `claim:<k>=<v>` | principals whose token has that claim value |
| `prop:<name>` | each subject the named property of the object names: one name, or a list of names (object policies and property ACLs; admits no one on an object with no data) |
| `inherited` | whoever a folder above lets read it ([only in an object policy's `read` list](#share-what-is-below-a-folder)) |
| `creator` | the owner of the object that is written or deleted ([only in `write` and `delete` of a folder's policy](#who-may-create-below-a-folder)) |
| `readers:<path>` | whoever may read the object at `<path>`, checked live (verb policies only) |

A new verb defaults to `owner` for `execute`, `read` and `write`. The deployer can share
it by setting `exec=public` at deployment or editing its [policy](../http-api.md#verb-properties).

**A new object is private.** Without a `$policy`, only its owner can read, write or delete it.
Name its readers in `$policy.read` to share it. An object that `anonymous` owns is readable by everyone,
so on a server without authentication every object is. Undeclared
properties follow the effective object policy. Property ACLs can narrow access further, and
`final` makes a property write-once. See [the data plane](../http-api.md#data-plane-the-noun).
A property's read ACL hides its value. Whoever may read the object still learns that it was written, when and by whom,
from its [events](../http-api.md#event-streams-sse). To keep that private too, store the value in an object of its own.

`publish` decides who publishes events to the object's topic. It can name the code that publishes as well as the
principal it runs as: `code:owner` admits verbs the object's owner wrote, whoever runs them. Without a list, only the
owner and the owner's code may publish, unless the operator sets another default. See
[Who may publish to a topic](../http-api.md#who-may-publish-to-a-topic).

A caller can ask what it may do with an object before trying: `GET /act/<object>?meta=access` answers its own `read`, `write`, `delete` and `manage` decisions, and says nothing about anyone else (see the [HTTP API](../http-api.md)). `GET /act/<object>:<verb>/access` does the same for a verb: which definition the path runs, whether it runs as its owner, and whether the caller may read and run it ([details](../http-api.md#your-own-access-to-a-verb)).

### Share what is below a folder

An object can say who reads what is stored below it. Alice shares a collection with everyone, and each entry stays its writer's own to change:

```json
{"title":"Link shelf","$policy":{"read":["public"],"inherit":["read"]}}
```

An object below `links` that has no `$policy` can now be read by everyone `links` names, and by its own owner. In that list `owner` means the owner of `links`. Writing and deleting stay with each object's owner, also when a verb stored it.

- The nearest object above with a `$policy` decides. If `links/drafts` has a `$policy` without `inherit`, what is below `links/drafts` is private again.
- An object with a `$policy` of its own is not affected. A person who puts something into somebody else's folder and wants to choose the readers stores a `$policy` with it.
- To add one more reader without repeating the folder's list, name `inherited`: `{"$policy":{"read":["inherited","sub:guest"]}}` admits the guest and whoever the folder lets in, now and later. It does not admit the object's own owner unless the folder does, so add `owner` if you need it. Where nothing above names readers it admits nobody. It is refused in every other list.
- `inherited` lets a person see a connector or a secret, not use it. Name whoever may use it.
- `GET /act/<object>?meta=policy` shows its owner where the readers come from, in `readFrom`.
- The folder's owner can open or close what is below it at any time.

To let the folder decide about writing and deleting too, use `"inherit": true`, described under [Who owns a new object](#who-owns-a-new-object). It needs `RESTACT_POLICY_INHERITANCE`; without it the server refuses that form with `400`.

### Who finds an object

Whoever may read an object finds it in `GET /act`. An object's `$policy` can name other people with `list`:

| `$policy` | Effect |
|---|---|
| `{"read":["owner"],"list":["public"]}` | Everyone sees the path in a listing. Only the owner opens it; anybody else gets `403`. |
| `{"read":["public"],"list":["owner"]}` | Everyone who has the path can open it. It appears only in the owner's listing. |
| `{"read":["public"],"inherit":["list"]}` on a folder | Everyone sees the names of what is below the folder. Each object stays private to its owner. |

`list` is exact, so name `owner` if you want to find your own object. Three things to know before you use it:

- An unlisted object is not a secret. Its path can turn up in another object, in a link somebody passes on or in a log. Only `read` protects the content.
- The name of a folder is part of every path below it. To keep a folder and its objects out of listings, give it a narrow `list` and `"inherit":["read","list"]`.
- A path can say too much. `requests/alice-smith-refund` tells everyone on `list` what Alice asked for. Use ids that say nothing.

A verb's `obj.query` and `obj.shape`, and a `?scope=subtree` stream, show only what the caller may both read and list. Send `list` only when discovery advertises `object-list-policy`.

## Who owns a new object

The first principal to write an object at a path where nothing exists owns it. Ownership attaches to the path being created, not to its neighbours: a principal that creates `ws/notes` beneath someone else's `ws` owns `ws/notes`, as long as the policy that applies at that path lets it create there. The default policy on a path with no governing policy admits any authenticated principal. Only an anchor says who may create beneath it: the owner of `ws` has no say over who creates `ws/notes` unless `ws` is one.

On a host shared by several tenants this means a child path under another principal's object can be taken by whoever writes first. To keep that in your hands:

- Create the top-level containers yourself, as the operator, before users arrive, and create each container before the objects that belong under it.
- Turn on `RESTACT_POLICY_INHERITANCE` and mark the containers as anchors: an object whose `$policy` carries `"inherit": true` governs every path below it that has no nearer anchor. A first write under an anchor is admitted only when the anchor's [`create` list](#who-may-create-below-a-folder), or its `write` list where it has none, admits the writer, so an anchor with `"write": ["owner"]` and no `create` lets only its owner create beneath it. Deleting an anchor needs the authority to write its `$policy`, whatever its `delete` list says, and is refused `409` (`governing-anchor`) while an object below it still takes its policy, or the readers `inherited` stands for, from it: delete those objects, give each a `$policy` of its own without `inherited`, or remove the `inherit` marker first.
- Turn on `RESTACT_GOVERNED_CREATION` as well. A creating write outside every anchor is then refused `403` unless it carries a `$policy` of its own, so no one can quietly take an ungoverned path. Verbs can never write `$policy`, so a verb that creates objects outside an anchor is refused too.
- Set `RESTACT_CREATION_ALLOW` to limit which accounts may create an object where no anchor governs, for example `role:editor,sub:ops-1`. Below an anchor the anchor's `create` or `write` list decides instead, and with `RESTACT_POLICY_INHERITANCE` off the list decides every creation. A verb that runs as its caller is judged as the caller, and a delegated agent as the person it acts for. A `runs_as=owner` verb, a lifecycle hook and a schedule or subscription firing carry only a subject, so a role, group, scope or claim entry does not admit them: list the owner with `sub:` (or use `public`). Startup seeds and the usage rows of an llm budget are exempt.
- Use ids that cannot be guessed where a path would otherwise be predictable.

See [Configuration](../configuration.md) for the settings.

### Who may create below a folder

The `write` list of a folder decides who creates below it, and also who changes what is below it and the folder itself. Where these are different people, the folder's `$policy` names the first in `create`, and lets each author keep their own objects with `creator`. Both exist only in a `$policy` with `"inherit": true`, and only on a server with `RESTACT_POLICY_INHERITANCE` on, which is off by default. Check that discovery advertises `object-create-policy` or `creator-matcher` before you send the word.

- Without `create`, `write` decides who creates. With it, `create` decides creation alone, and it is exact: the folder's owner creates nothing below when left out. It takes the same entries as `write`, without `inherited`, `readers:` and `creator`, and `owner` in it is the folder's owner.
- A creation is a write where nothing is stored. Every later change needs `write` or `delete`, also from the person who made the object.
- `creator` stands only in `write` and `delete`. It admits the recorded owner of the object written or deleted, never an anonymous one. `owner` stays the folder's owner. Ownership itself does not change.
- `creator` gives rights over data only: none to define or remove a verb on the object, and none to set a `$policy`.
- The right lasts while the list names `creator`. A person who has lost the right to create below the folder keeps their own objects.

[A forum](access-control.md#run-a-forum) shows both words together.

## Anonymous callers

Once any authentication is configured (a JWT secret, OIDC, or a trusted identity header), anonymous callers can read public data and invoke public actions. Deploys, verb management writes, and data-plane `PUT`, `PATCH` and `DELETE` answer `401` for them, and `GET /act/<object>?meta=policy` answers `404`, since an anonymous caller owns nothing to set. A verb's execute policy still decides whether an anonymous caller may invoke it. Such a verb can change what `anonymous` owns, except [seeded objects](../seeding.md#what-the-host-does): in their `write` and `delete` lists `owner` does not match an anonymous caller.

With no authentication configured, the deployment is open on purpose: every caller is anonymous and therefore the owner of anything anonymous created. Do not expose such a host beyond loopback.

## Who may define a verb

With [strict binding](verbs-and-objects.md#binding-modes), creating a verb on an object
or replacing its code requires **both ownership of the object and permission to write it**.
For a route such as `books/{id}:review`, the host checks the object at `books`.
[`creator`](#who-may-create-below-a-folder) in the `write` list does not count for this.
Implicit binding skips these object checks.

Replacing code with `POST /act/modules` at an existing route, or `PUT …/code` on a
definition stored there, also requires the verb's `write` permission. Where the verb is only
inherited, `PUT …/code` [creates your own definition](../http-api.md#overriding-an-inherited-verb). Only the verb owner can replace a `runs_as=owner` verb.
Rolling back to a version in that route's own history skips the object ownership and
write checks. The verb's access rules still apply, and strict binding still requires the
object to exist.

With authentication enabled, only an operator named by a `sub:` entry in
`RESTACT_ADMIN_RESET` can deploy, replace or roll back a verb at the service root
(`:review`) or on a route starting with a wildcard (`{id}:review`). Strict binding
rejects leading wildcards even for operators. See [Configuration](../configuration.md#who-may-define-a-verb-where)
for the full rules.

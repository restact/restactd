# Identity and authority

Every request is made by a principal, and a verb acts with that principal's authority. This page covers who the principals are, how access rules are written, and what changes once you turn authentication on.

## Principals

The host resolves the caller from the request through an ordered chain: a trusted identity header from a proxy (if configured), a verified OIDC bearer token (if configured), an HS256 bearer token, and finally anonymous. The first source that yields a named principal wins. A principal has a subject, and optionally roles, scopes and groups. Setup is in [Add authentication](../guides/authentication.md).

With no authentication configured, every request is the `anonymous` principal. That is meant for local development on loopback. The subject name `anonymous` is reserved, and a credential that claims it is refused.

## Run as the caller

A verb executes as the principal that called it. Its effective authority is the intersection of:

- what the caller is allowed to do,
- what the verb declared it needs (its imports and call graph),
- what the target's policy allows.

A verb therefore cannot do anything the caller could not do directly, unless it is deployed to run as its owner. When verbs call verbs, each callee runs with at most the caller's authority. Cost is charged to the caller.

A verb can read who is calling through the `identity` capability: `subject`, `is-anonymous`, `roles`, `scopes`, `groups`, individual token claims, `actor` (`delegated` when a delegation bounds the call) and `subject-kind`. By default `subject` is a pairwise identifier (opaque, stable for one user towards one verb owner, different between owners) and `claim` returns nothing except operator-listed names; `subject-kind` says whether the host gives `pairwise` or `real` values. That lets it key data per user or record an audit line. To store the real subject (for a `prop:` matcher), a verb with `object` calls `set-subject`, which on a pairwise host needs the caller's token to carry the `identity:disclose` scope: the caller agrees to it. It cannot change the identity itself.

[Walkthrough: one verb, two callers](../guides/caller-walkthrough.md) shows this on a running server.

### Running as the owner

A verb deployed with `?runs_as=owner` is the exception. It runs with its owner's subject-only authority, like a setuid program. Inside it `subject` is the owner; `invoker`, available only to a verb deployed with `?invoker=1`, returns the subject that started the call tree. The execute check still runs against the real caller, and the bill still goes to the caller. Use it for a privileged operation the platform deliberately exposes, such as a write that only the owner could otherwise perform. Lifecycle hooks work the same way: they run as the principal who deployed the hook, not as the user who triggered it.

That authority is lent to everything such a verb composes, and to everything a hook composes, and to every schedule or subscription firing, which also runs as its registrant. A verb in one of those trees that does not run as its owner runs only if its own owner wrote its current code with their own full credential. If another principal wrote it (a write-share holder, say), the call fails with `503` `unavailable`. If the owner's delegated token wrote it, the call fails with `403` `delegation-bound`. Either way the verb does not start, and the answer is the same for every caller. The owner ends the refusal by saving the code again with their own credential; a policy or props write does not. To find the verb, the owner looks at the verbs the request reaches: `ownedByCaller` `false` in discovery on a verb they own, and `deployedBy` and `deployedVia` in its history, are signs that they did not write all of it, but neither is complete (a verb reowned to its writer and an agent that saves unchanged bytes again show neither), so when in doubt they save each verb they own that the request reaches again with their own credential. Saving a verb records the owner of the verb each of its exact routes reaches now, so check who owns each one first: a verb another principal put at a more specific route is a shadow, and saving would lend it the owner's authority. A native verb is exempt, and a verb owned by the anonymous principal (a seeded one) is refused under a real owner's authority. A call made directly, as its caller, is unaffected.

The verb must also belong to an owner the lender chose. Such a frame runs a verb that does not run as its owner only when the verb's owner is the principal whose authority is lent, or the owner the calling verb recorded for that exact call when its own owner last wrote it. A `*:name` pattern records nothing, and neither does a route that reached nothing at that write, so the pattern reaches only the lender's own verbs. A more specific definition that another principal's object holds at a declared route is refused too. Both fail with `503` `unavailable`, and the calling verb's owner first finds who owns the verb the route reaches: for a shadow another principal deployed at a more specific route, naming it in `calls` would lend it the owner's authority, so the fix is the route, and only a verb the owner chose is named exactly in the calling verb's `calls` when they save it again. A verb that runs as its owner is not refused; it runs as its own owner and carries none of the lender's authority.

## Policies and matchers

Verbs, individual object properties and whole objects each carry an access policy. A policy maps actions to lists of matchers. A verb policy takes `owner`, `read`, `execute` and `write`; managing a verb is always owner-only. An object `$policy` takes `read`, `write` and `delete`. A request is allowed if any matcher in the list admits the principal.

| Matcher | Admits |
|---|---|
| `public` | everyone, including anonymous callers |
| `owner` | the object's or verb's owner |
| `sub:<id>` | one subject |
| `role:<r>` | principals holding a role |
| `group:<g>` | principals in a group |
| `scope:<s>` | principals whose token carries an OAuth scope |
| `claim:<k>=<v>` | principals whose token has that claim value |
| `prop:<name>` | the subject stored in the named property of the object (object policies and property ACLs; admits no one on an object with no data) |
| `readers:<path>` | whoever may read the object at `<path>`, checked live (verb policies only) |

A new verb defaults to `owner` for `execute`, `read` and `write`, so on a host with authentication only its deployer can run it until the policy is widened (for example `{"execute":"public"}` on `…:verb/policy`). The first writer of an object becomes its owner, and a verb's deployer owns the verb. Object-level `$policy` sets a baseline `read`, `write` and `delete` rule for an object, and property ACLs can narrow it. A property can also be declared write-once. For per-instance rules, `prop:<name>` admits the subject named by that object's own `<name>` value. The routes for editing policies are in the [HTTP API](../http-api.md).

## Who owns a new object

The first principal to write an object at a path where nothing exists owns it. Ownership attaches to the path being created, not to its neighbours: a principal that creates `ws/notes` beneath someone else's `ws` owns `ws/notes`, as long as the policy that applies at that path lets it write there. The default policy on a path with no governing policy admits any authenticated principal. A parent does not hand out a separate right to create beneath it, and the owner of `ws` has no say over who creates `ws/notes` unless `ws` is an anchor.

On a host shared by several tenants this means a child path under another principal's object can be taken by whoever writes first. To keep that in your hands:

- Create the top-level containers yourself, as the operator, before users arrive, and create each container before the objects that belong under it.
- Turn on `RESTACT_POLICY_INHERITANCE` and mark the containers as anchors: an object whose `$policy` carries `"inherit": true` governs every path below it that has no nearer anchor. A first write under an anchor is admitted only when the anchor's `write` policy admits the writer, so an anchor with `"write": ["owner"]` lets only its owner create beneath it. Deleting an anchor needs the authority to write its `$policy`, whatever its `delete` list says, and is refused `409` (`governing-anchor`) while an object below it still takes its policy from it: delete those objects, give each a `$policy` of its own, or remove the `inherit` marker first.
- Turn on `RESTACT_GOVERNED_CREATION` as well. A creating write outside every anchor is then refused `403` unless it carries a `$policy` of its own, so no one can quietly take an ungoverned path. Verbs can never write `$policy`, so a verb that creates objects outside an anchor is refused too.
- Use ids that cannot be guessed where a path would otherwise be predictable.

A dedicated permission to create beneath an object, granted by the object's owner, is planned. Until it exists, the steps above are the way to control who may create where. See [Configuration](../configuration.md) for both variables.

## Anonymous callers

Once any authentication is configured (a JWT secret, OIDC, or a trusted identity header), anonymous callers can read and invoke public actions but cannot mutate. Deploys, verb management writes, and data-plane `PUT`, `PATCH` and `DELETE` answer `401` for them, and `GET /v1/<object>?meta=policy` answers `404`, since an anonymous caller owns nothing to set. A verb's execute policy still decides whether an anonymous caller may invoke it.

With no authentication configured, the deployment is open on purpose: every caller is anonymous and therefore the owner of anything anonymous created. Do not expose such a host beyond loopback.

## Who may define a verb

Replacing the code of an existing verb is governed by that verb's write policy. Defining a verb at a new route depends on the binding mode (see [Verbs, objects and routes](verbs-and-objects.md#binding-modes)): under `strict` you must own the object you deploy onto. On a host with auth configured, every verb at the service root or on a leading-wildcard route is limited to an operator subject, a `sub:` entry of `RESTACT_ADMIN_RESET`. The full rules are in [Configuration](../configuration.md#who-may-define-a-verb-where).

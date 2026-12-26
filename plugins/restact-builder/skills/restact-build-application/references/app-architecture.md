# Application architecture on REST:ACT

Design guidance for modeling an app as objects + verbs + policies. Read before writing the
seed — the object model drives everything downstream.

## Objects first

Everything in a REST:ACT app hangs off **objects** — server-side data at `/act/<path>`, a plain
noun you `GET`/`PUT`/`DELETE`. Model the domain as an object tree before you think about verbs:

- **Prototype/collection nodes** (`app`, `app/widget`) hold shared config and are the anchor for
  inherited verbs. Concrete instances live beneath them (`app/widget/1001`).
- **Per-principal objects** key on the subject (`users/<subject>`) so a caller owns their own row. A verb's `caller.subject()` is a pairwise id by default (ADR-0173), so it keys per-owner data but is not the login name; record the real subject with `obj.setSubject` when a `prop:` matcher or a `sub:` grant must name the caller.
- **System objects** (`system`, `registry`) hold app-wide singletons (config, counters).

The path *is* the hierarchy, and the hierarchy *is* the inheritance chain (next section). Choose
paths so that "a verb that should apply to all widgets" binds naturally to `app/widget`.

## Function vs action — the verb taxonomy

Declare the kind at deploy; the host enforces the HTTP method and the purity contract.

| | **Function** (`GET`) | **Action** (`POST`) |
|---|---|---|
| Purity | Pure, side-effect-free | May mutate state |
| Cacheable | Yes | No |
| May `object.set` / `publish` | No — `403 forbidden-side-effect` | Yes (with the grant) |
| May compose | Functions only | Functions or actions |
| Use for | reads, projections, renders, queries | writes, state transitions, emits |

A read-time transform (render Markdown → HTML, resize an avatar) is a **function**; a counter
bump, a state machine step, a message send is an **action**. Deploying a state-writing verb as a
function is a common bug — it deploys fine but fails at first invoke.

## Entity `{id}` binding + ancestor-walk inheritance

A verb binds to a **pattern**, and resolution walks the object's ancestry choosing the deepest
(most-specific) match:

- **Collection** (`app/widget:view`) — applies to `app/widget` and, by inheritance, every object
  beneath it.
- **Entity** (`app/widget/{id}:view`) — applies to each concrete `app/widget/<id>`; `{id}` is the
  bound instance. A literal entity definition (`app/widget/1001:view`) overrides a same-depth
  `{id}` wildcard. Between two patterns at one depth, the first segment from the left where one is
  literal and the other is `{id}` decides, whatever the deploy order.
- **Unbound** (`:tool` at the root) — a verb not tied to a specific object subtree. On a host with auth configured, only the operator may deploy one.

So one `app:view` deployment serves the whole tree; you override only where an object needs
different behavior. This is the central idea — general behavior defined once, specialized by depth.

## Property data vs verb-managed state

Two places state can live; choose deliberately:

- **Object properties** (data plane) — declared properties with per-property ACLs (`read`/`write`
  matcher lists), scope (`instance` default, or `shared` = one value on the definition ancestor),
  `final` (write-once), `inherit` (opt-in value inheritance up the ancestry; a caller gets an inherited value only if
  they could read it on the ancestor that holds it, and only on an object that has stored data of its own; one read
  inherits at most 32 MiB parsed, else `507`; a bound verb is not refused and resolves each value when it asks), and a `default`.
  Directly `GET`/`PUT`-able (subject to ACLs). Use for the object's own durable fields.
- **Verb-managed state** — a verb reads/writes properties via the `object` capability under
  run-as-caller rules (it can never write what the caller couldn't). Use when a write needs
  validation, derived fields, or an emit that a raw `PUT` wouldn't perform.

A property's ACL only **narrows** the object's own policy (ADR-0112): a write needs the object's
`write` grant **and** the property's `write`, a read needs both `read`s, and `owner` in an ACL is the
*object's* owner. So a property a *verb* writes on objects it does not own (a public counter) cannot be
opened by declaring `write:["public"]` — make the counter verb `runs_as=owner` (an owner-run verb that
writes the owner's own object passes both gates), or keep the counter in `shared` scope (state of the
declaration, gated by its ACL only). A role-gated field such as `secret` needs its admins to hold the
object grant too (or an owner-run verb); an undeclared property is governed by the object's policy alone.

## runs_as = owner vs caller

- **Run-as-caller (default)** — the verb inherits the caller's authority; safe to let untrusted
  users upload, because their code can never exceed what they could do. This is the default and the
  right choice for user-facing verbs.
- **runs_as=owner (ADR-0044, setuid-style)** — the verb executes with its *owner's* subject
  authority no matter who triggers it. Use for a **curated mutation any caller may trigger but only
  the owner may perform**: a global counter advance whose backing object stays owner-only-writable, a
  moderation hook, a veto that must read owner-gated state. Caveat: a runs-as-owner frame carries the
  owner's SUBJECT only (no groups) — a matcher that needs the *caller's* groups must run as the caller. Everything such a verb composes (and everything a hook or a schedule or subscription firing composes) must be code its own owner wrote with their own credential: after a write-share holder or an agent replaces a helper, the call fails (`503` `unavailable`, or `403` `delegation-bound`) until its owner saves the code again, and a policy write does not end it. Those verbs must also belong to you or to an owner an exact `calls` entry reached when the verb was last saved; a `*:name` pattern reaches only your own, and another principal's verb, or a shadow another object's owner defines at a declared route, answers `503` until you choose that verb or the route stops reaching it. Saving a verb records the owner each of its exact routes reaches now, so check who owns each first: a shadow would be lent your authority.

## Role & group token design

Design the token vocabulary alongside the ACLs — they must agree:

- **`role:<r>`** — coarse capability tiers (`role:admin`, `role:moderator`). Minted into the token's
  `roles`. Good for management/admin gating.
- **`group:<g>`** — membership (`group:builders`). Minted into `groups` (needs the `caller-groups`
  feature). Good for shared-resource access where membership, not rank, is the question.
- **`scope:<s>` / `claim:k=v`** — OAuth-style scopes and arbitrary token claims, for finer or
  externally-issued authority.
- **`prop:<name>`** — the subject named by *this object's* `<name>` value (needs `prop-matchers`);
  valid only in property ACLs / object `$policy`. The per-instance pattern: a mailbox's `letters`
  readable by `prop:for` reads only to the subject that instance's `for` field names. A verb fills `for` with `obj.setSubject`/`setSubjectAt` (the real subject). On a pairwise host that call is refused `403` unless the caller's own token carries `identity:disclose` or the verb's owner started the work.
- **`owner` / `public` / `sub:<id>`** — the object owner, everyone, a specific subject.

Keep the set small and mint tokens whose claims exactly match the matchers your ACLs use.

## Who publishes to a topic

A verb with the `event` grant publishes only where the topic object's `$policy.publish` list admits it (feature
`event-publish-policy`). Without a list only the owner and verbs the owner wrote may. Choose per object: `code:owner`
for the application's own verbs whoever runs them, a `{"code","verb"}` entry for one route, or
`RESTACT_EVENT_PUBLISH_DEFAULT=owner,code:owner,code:sub:<app>` when members own the objects and `<app>` owns the
verbs. A verb that forwards a topic and payload from its input is open to anyone who may run it.

## Browser SSE — the same-origin / reverse-proxy caveat

An object supports Server-Sent Events: a bare-object `GET` with `Accept: text/event-stream`
subscribes to its topic. For a **browser** client:

- **Cross-origin** browser access needs `RESTACT_CORS_ALLOW_ORIGIN` set (unset = same-origin only).
  No credentials are reflected (bearer-token auth, not cookies), so `*` is legal and grants no new
  authority — but the SPA must send the bearer explicitly. Under `*`, a cross-origin write must be
  one that needs a preflight (a JSON body or another non-simple `Content-Type`, or a non-POST method; the bearer header alone does not count); a form or `text/plain` POST is
  refused (ADR-0117).
- **An open SSE stream is exempt from the request timeout** (its request body is still bounded by it), but the stream is capped by
  `RESTACT_MAX_SSE_STREAMS` (one account holds at most a quarter of it, then `429`) and `RESTACT_SSE_MAX_SECS` (after
  which the client reconnects with `Last-Event-ID`). A browser `EventSource` does not retry after a refusal and cannot
  see its status: watch for `readyState` `CLOSED`, or use `fetch`. Each open stream also holds a connection counted by `RESTACT_MAX_CONNECTIONS`. Design the client to reconnect and resume from the cursor.
- Every verb response gets `nosniff` + a strict CSP from the host (SVG/XML downloads as an attachment), so a verb
  emitting attacker-controlled data cannot run script in the browser (the CSP blocks it) and cannot be sniffed into another type, but **don't serve such output same-origin with privileged cookies** — keep the API on its
  own origin, or rely on bearer auth (no ambient cookie authority). The CSP's bare `sandbox` gives the response an opaque origin and stops a meta refresh from navigating the reader, but remote images and CSS URLs still load. Its `frame-ancestors 'self'` means an app on
  another origin cannot `<iframe>` a verb URL: fetch the HTML and show it in a `srcdoc` or `blob:` frame whose `sandbox`
  attribute never includes `allow-same-origin` (the host's CSP does not reach that frame).

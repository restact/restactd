---
status: proposed
summary: >-
  Proposes `object.create-private` (feature `object-create-private`): a verb whose runs-as-caller principal owns the governing anchor creates a non-existent object born with a host-templated, marked `$policy` admitting the owner and at most one subject the anchor already admits. Verbs still supply no policy text. Not implemented.
---
# ADR-0099 — Host-templated private creation from an elevated verb (`object.create-private`, feature `object-create-private`)

- Feature token: `object-create-private`
- Env flag: none of its own. The function needs governing anchors to exist, so it is in service —
  and its token advertised — only on a host with `RESTACT_POLICY_INHERITANCE=1`
  ([ADR-0062](0062-prefix-inherited-object-policy.md)); see D7.

## Context

An embedder asked for a way to create per-subject private subtrees from an elevated verb. The
proposal opens the standard change as a new host-templated `object` function under its own feature
token, additive within `rest-act:plugin@0.1.0`, with three constraints: the subject source is
**B0** (the host constrains every grant to the governing anchor's existing audience), the template
is **marked** (`inherit: true`), and an embedder SHOULD guard its use (D10). This ADR is not yet
implemented; the embedder still needs it.

### The product failure

Applications built and reviewed end to end hit this: *"A verb may not write `$policy`, so per-user privacy cannot be created at run
time and must be owner-provisioned before anyone acts. A principal the owner has not provisioned
can never be a drawer / have a conversation, with no in-app path to fix it."* Three multi-user pilots hit it.
The shape every one of them wanted is the same: an application's own elevated verb, acting as the
workspace owner, creates a per-member subtree (a drawer, a conversation) that only the owner and
that member can see — at the moment the member first acts, not at provisioning time.

### The refusal is a design, and this ADR records where it lives

The refusal is not a defect. [ADR-0062](0062-prefix-inherited-object-policy.md) R2:
*"No caller-parity relaxation, no object-policy-write token, no WIT or js-runner change. Verbs remain
forbidden to write `$policy` at any tier (`set`/`set-at` reject `$`-names). All `$policy` writes stay
client-side authenticated `PUT`s."* Restated by
[ADR-0085](0085-governed-creation-gate.md) D3: *"Verbs stay policy-blind (R2): no WIT, js-runner or
capability change."* No guest-visible policy-writing surface
has ever existed; this ADR proposes the first, and deliberately the narrowest one that closes the
failure.

### The baseline

Every verb-API write path refuses `$`-names (`'$policy' is a reserved system field`, `403
forbidden`): `object_set_at`, `object_set_at_if` and `buffered_prop_write_check` in
`wasm_exec/data.rs`, and `buffer_foreign_set` at the `atomic-invocation` level, all through
`is_reserved_property` in `wasm_exec/props.rs`. A `runs_as=owner` frame can create a child object
under a governing anchor, but the child is owned by the switched principal (the anchor owner), not
by the caller who triggered the verb. The one place a `$policy` is admitted is `check_object_write`'s
`$policy` arm; it is reached by the data plane and by two host-templated writers
(`budget::birth_row`, the ADR-0095 ledger row, and `secrets::birth_policy_json`, the secrets
mount's owner-only record, ADR-0087). Those two are the **host-authored idiom** this ADR generalizes
into one guest-callable function: the host writes the record, the guest supplies no policy text.
`RESTACT_ISOLATION=process` and the `atomic-invocation` level are inference, not measurement: the
refusal sits in `ExecCtx`, which parent and worker construct identically (ADR-0085 D1's argument).

### The design line (six conjuncts)

**(a)** creation-time only: the object must not exist and nothing is ever re-policied (D3);
**(b)** host-templated by default: the verb names at most a subject (D5); **(c)** a distinct
function under its own token, never a relaxation of `set`/`set-at`'s reserved-name refusal (D1,
D9); **(d)** in the verb frame the manage authority is necessary: no `check_object_write`
fallback, and an ungoverned path refuses (D2); **(e)** the invoking caller is never consulted by
the authorization gate (D2, D8); **(f)** an embedder guards use of the capability (D10).

## Decision

### D1 — One additive function on the `object` interface, under its own token

`wit/object.wit`'s `object` interface gains one function, in the same package version, exactly as
`set-at-if` (ADR-0061), `query` (ADR-0071) and `path` (ADR-0080) did. The frozen worlds in
`world.wit` are untouched. Draft §The guest contract (WIT) is the governing rule: *"An existing
interface MAY equally gain a NEW method … provided the new method is bound to its own feature
token."* It does not bump the frozen `rest-act:plugin@0.1.0` world.

The proposed normative WIT text (the interface, not an implementation):

```wit
    /// Create an object at `path` under a governing anchor the runs-as-caller
    /// principal OWNS, born with a HOST-AUTHORED, MARKED `$policy` (ADR-0099,
    /// feature `object-create-private`). The record is templated per grant:
    /// `read` admits `owner`, plus `sub:<subject>` only if the anchor's own
    /// stored `read` policy admits that subject; `write` admits `owner`, plus
    /// `sub:<subject>` only if the anchor's `write` policy admits it; `delete` is
    /// owner-only; `inherit: true`, so the new object governs its own subtree.
    /// `subject = none` (or the principal's own subject) yields the owner-only
    /// record. The verb supplies NO policy text.
    ///
    /// Refused (`forbidden`, nothing written) when `path` holds any stored data
    /// or any stored key exists beneath `<path>/`; when no marked anchor governs
    /// `path`; when the anchor's owner is not this principal; when the anchor's
    /// `write` policy would refuse the create (rule 5, its 403/404 split
    /// unchanged); or when the anchor admits the subject for neither grant.
    /// `invalid-input` on a malformed subject. `unsupported-feature` on a host
    /// that does not advertise the token; `unsupported-consistency` inside an
    /// `atomic-invocation` frame. Effectful: `function` verbs may not call it
    /// (`forbidden-side-effect`). The authorizing identity is the runs-as-caller
    /// principal alone — never the real caller of a runs-as-owner invocation;
    /// `path` and `subject` select the target and the named grant, and confer
    /// no authority that principal lacks.
    create-private: func(path: string, subject: option<string>)
        -> result<_, invocation-error>;
```

Scripting surface: `obj.createPrivate(path, subject)` in the js-runner, throwing the SOH
host-error envelope like every other host error (`code` first, then the message — the envelope
CAS loops already parse for `precondition-failed`). The verb then writes data into
the new object with `set-at` as today; the owner is in `write`.

**Names, settled.** `create-private` / `obj.createPrivate` / token `object-create-private`. The
name says what the record buys — an object private to the owner and at most one named subject —
rather than how (`create-governed`, `create-anchored` describe every governed create;
`create-with-subject` names the argument, not the effect; `create-scoped` collides with OAuth
scope vocabulary the policy grammar already uses). Recorded as a settled choice, not an open
question.

### D2 — Who may call it: the authorizing identity is the frame's principal, which must own the governing anchor

Admission is the **existing manage-authority decision**, made necessary (conjunct (d)):
`ExecCtx::authorize_policy_write(path, &empty, principal)` must return
`Ok(true)` with a marked anchor governing `path` (`nearest_marked_anchor` is `Some`; the helper alone also admits an
ungoverned creator, so the function checks the anchor first) — a marked anchor governs `path` **and** the frame's principal matches that anchor's
`$owner` (through `Subject::Owner`, so the anonymous-owner case behaves as everywhere else).

- `Ok(false)` — no marked anchor governs the path — **refuses** `forbidden`, message
  `creating '<path>' with a policy from a verb requires a governing anchor`. This is the line
  that keeps ADR-0085 D3's (a verb cannot create an object at an ungoverned path) true: the function never reaches
  `check_creation_gate`'s self-anchoring branch, because it refuses first. On a host without
  `governed-creation`, the same refusal applies — the function does not fall back to
  first-writer-owns at an ungoverned path.
- `Err` — an anchor someone else owns — surfaces the **existing** message unchanged: `writing
  '$policy' on '<path>' requires the owner of governing anchor '<anchor>'`.

Why the data plane's admission must not be copied: `check_object_write`'s effective admission for
`$policy` is `(name == "$policy" && policy_write_authorized) || object_owner.is_none() ||
effective.allows_write(principal)` . In the data plane the principal is the
authenticated client, so "the anchor's `write` admits me" is the right bar. In a `runs_as=owner`
frame the principal is the anchor owner (in every embedder shape the verb's deployer owns the
anchor it writes under), so `effective.allows_write(principal)` is trivially true and
`object_owner.is_none()` is true for every create — the expression would let **any**
execute-admitted caller drive a verb to plant **any** policy on **any** new object under the
owner's tree. Hence the strict form, with neither fallback.

**The gate is principal-based, not frame-kind-based.** It does not ask whether the frame is
switched. In a `runs_as=caller` frame the principal is the real caller, and the gate admits
exactly the callers who could already `PUT` the same record with their own bearer — the anchor's
owner — so no authority is created there either; a caller who does not own the anchor is refused,
which is precisely the product failure the elevated frame exists to route around. The function is
*useful* in a `runs_as=owner` frame and *harmless* outside one; a frame-kind test would add a
concept the object interface does not otherwise have (ADR-0080 deliberately made `path`
frame-kind-blind) for no authority gain. Conjunct (e) is met as stated: in a switched frame the
real caller's identity, roles, groups and claims never enter the decision — the acceptance case
(alice owns what bob triggered) is exactly this. The absolute is scoped to **identity**: the
`path` and `subject` arguments are input, caller-influenced or not, and they do decide the
*outcome* — which target is tested, which grant is named — but they confer no authority the
frame's principal lacks; every test they select is evaluated against that principal and the
anchor's stored policy alone.

### D3 — Existence: two tests, decided under the target's write lock (conjunct (a), tightened)

Both tests are decided inside `write_object_props_pre`'s existing `with_locks(&[object_path])`
critical section, against the freshly reloaded attrs — the same place
`was_created` is decided today.

1. **The path holds no stored data.** The notion is `write_object_props_pre`'s `was_created =
   fresh.is_empty()`
   which the host's own comment calls *"the same notion of
   existence the object listing (`GET /act`) uses"* — **not** `check_creation_gate`'s
   `$owner`-present test. The difference is a hole: the buffered bound
   `object.set` writes an object's data **without** stamping `$owner` (the commit
   path passes `stamp_owner: false`), so an object first written that way holds content and no `$owner`. An
   `$owner`-keyed test would let the function plant a marked, restrictive policy on that
   existing content — hiding it from every editor who could read it a moment before. Refused
   `forbidden`, `'<path>' already exists`.
2. **Nothing is stored beneath the path.** No stored key exists under `<path>/` — the same prefix
   notion the object listing uses. The record is marked (D5), so it would govern its whole
   subtree: `nearest_marked_anchor` is an ancestor walk resolved on every access
   by `effective_object_policy`, and the existing test
   `governed_creation_admits_self_anchoring_marked` asserts exactly that becoming (*"ws2 is now an
   anchor"*). An interior path with no attrs of its own but populated children (`ws/A/notes`
   empty; `ws/A/notes/n1…n99` holding other editors' content) is an ordinary state in this store,
   and planting the record there would re-policy every child one segment up — the same hole as
   test 1, one level higher. Refused `forbidden`, `'<path>' has descendants`. After the refusal,
   `nearest_marked_anchor("ws/A/notes/n1")` still resolves to the outer anchor — the acceptance
   test pins that, not merely the 403.

**Never a rewrite.** There is no path by which the function touches an existing `$policy`;
the marked-self rewrite rule (ADR-0064, in `may_set_policy`) is never consulted.

**The window, stated rather than implied.** The lock serializes only the *target* path. The
prefix read in test 2 is therefore point-in-time: a child created by another writer between the
prefix read and the plant is **captured** by the new marked record. This is the same class of
window the data plane's own create-then-govern sequence has today, and distinct from the
anchor-read race in D5's note. The ADR does not claim the scan is atomic over the subtree.

### D4 — Creation admission: rule 5, as for any first write

After D2 admits, `check_creation_gate` runs exactly as for any first write under
a governing anchor: the anchor's `write` policy must admit the frame's principal, with the
existing 403/404 oracle split unchanged. An owner who is not in their own anchor's `write` list is
refused here, exactly as their client `PUT` would be. Ordering is D2 → D3 → D4 → the write: the
manage authority is decided before existence so that an unauthorized principal receives the
authorization refusal and never an existence oracle (the same reason `write_object_props_pre`
places the connector birth refusal after its authorization gates).

### D5 — The template: B0, marked, host-serialized

The host builds the record and writes it through `write_object_props_pre` as the frame's
principal, in the creating write, so `$owner` is stamped by first-writer-owns to that principal:

```text
ObjectPolicyRecord {
    read:    ["owner"]  + ["sub:<S>"]  iff the anchor's read  policy admits S,
    write:   ["owner"]  + ["sub:<S>"]  iff the anchor's write policy admits S,
    delete:  ["owner"],
    inherit: true,
}
```

Serialized host-side through the same `ObjectPolicyRecord` shape every stored `$policy` uses, so
it round-trips through `?meta=policy` like any other record. No guest-authored text enters the
record: the host prepends `sub:` itself, so whatever `S` contains parses as a `sub:` matcher and
nothing else — `public`, `role:`, `group:`, `scope:`, `claim:` and `prop:` are inexpressible by
construction, and the template cannot un-private anything.

**B0, interpreted: "the anchor admits S" is an evaluation, not a string match.** The bound reads
*"read only if the anchor's own stored `read` names the subject."* This ADR takes *names* to mean
*admits*: the anchor's own stored `read` (resp. `write`)
list, evaluated against a synthesized principal carrying subject `S` and nothing else — the
ADR-0044 attenuation, the owning-subject-only principal shape the host already synthesizes — with
the anchor's `$owner` and attrs as matcher context. Consequences, each deliberate: a `sub:S` entry
admits; `public` admits (an anchor that already lets everyone read cannot be exceeded by a record
that lets one named subject read — the new object is *narrower* than its anchor, which is the
point); `owner` admits only when `S` is the anchor's owner (then the owner-only record results,
below); `role:`/`group:`/`scope:`/`claim:` never admit a subject-only principal (no claims, fail
closed — an anchor that admits its members by role cannot use the capability for them until they
are named); `prop:<name>` admits when the anchor's stored `<name>` equals `S` (the anchor's own
author chose that rule, and a writer of `<name>` could already grant `S` the anchor by it — no new
authority). The literal string match is recorded as a rejected alternative with the cliff it
produces. B0's *bound* is that the record's audience never exceeds the anchor's; the evaluation form
preserves exactly that bound, and it is flagged in Open questions so the interpretation is not
silent.

**Per-grant conjunction, independently.** `read` and `write` are decided separately: an anchor
with `read:[owner], write:[owner, sub:s]` — the drop-box shape — yields a record that lets `s`
write and never read. An `or` over the two lists would let a write-only submitter read content the
frame copies in, which is a widening inside the anchor. A subject the anchor admits for **neither**
grant is refused `forbidden`, `subject '<S>' is not admitted by governing anchor '<anchor>'`.

**Two edge cases.** `subject = none` yields the owner-only marked record (a private-to-owner
subtree — the secrets mount's `birth_policy_json()` shape, marked). `S` equal to the frame
principal's own subject yields the same owner-only record rather than a redundant `sub:` grant:
`owner` already names them. This matters in practice because an elevated verb that names `caller.invoker()` is
sometimes triggered by the owner.

**Subject grammar.** `S` is a bare subject id: non-empty, with no leading or trailing whitespace
(the matcher parser trims the whole token *before* splitting off `sub:`, so a trailing space is
silently normalized away while a leading space survives inside the id — `sub: alice` stores a
subject that never matches; in both cases the stored bytes would not say what the caller passed),
free of ASCII control characters, and within the host's existing subject length cap — the same
class of check the data plane applies to a restated `$owner` (`data_plane.rs`, *"must be a
non-empty subject string"*). Anything else is `invalid-input`. A `sub:` matcher never matches the
anonymous principal, so `S = "anonymous"` is admitted syntactically and inert semantically; the
ADR does not special-case it.

**Why marked (`inherit: true`).** The product need is a per-subject **subtree**. An unmarked
record governs one object only; children created beneath it fall back to the outer anchor and are
born readable by every editor — the defect returning one level down. A marked record makes the
new object the anchor for its subtree: creation beneath it is admitted by its own `write`
(`owner`, `sub:S`), so other editors cannot create there either. Three costs, stated: **(i)**
rewriting the record later is a manage act requiring its own owner — the verb's owner, via the
data plane, exactly as any anchor; **(ii)** **prefix capture** — "other editors cannot create
there" is equally the attack: a verb whose `path` argument is caller-influenced can be driven to
plant a marked record at a prefix other editors were about to use, and from then on nobody but
the owner and `S` can create beneath it — bounded by D3 (no data, nothing beneath) and by the
owner's ability to rewrite or delete the record, but real; **(iii)** **no bulk revocation** — an
object's own policy wins forever (`effective_object_policy`'s first branch,
`PolicySource::SelfPolicy`), so narrowing the anchor later — deprovisioning
a member — reaches **no** object the capability already created for them; each such record must
be rewritten or deleted one by one through the data plane by the owner. The template is marked despite (ii) and (iii).

**The anchor read is point-in-time.** `authorize_policy_write` and
`nearest_marked_anchor` read the *anchor's* attrs with `store.get_attrs` while the lock held is
the *target's*. The B0 evaluation at that site therefore races a concurrent anchor `$policy`
rewrite — the same pre-existing window the data-plane manage gate has today (the host's own
comment on the walk calls it a benign TOCTOU). "The anchor admits `S`" means at the moment of the
read; this ADR claims no more.

### D6 — Purity, consistency level, isolation

- **Effectful.** A `function` verb calling it receives `forbidden-side-effect` — the existing
  C2 rule, the `llm.complete` precedent (ADR-0095 D4).
- **Refused inside an `atomic-invocation` frame** with `unsupported-consistency`, performing no
  read and no write; the host **withdraws the `object-create-private` token at that level**,
  exactly the `object-cas` disposition (ADR-0046). Reason: D3's two
  existence tests and the plant must be decided as one step against committed state under the
  target lock; a buffered plant would be decided at buffer time and re-validated at commit,
  which is implementable (ADR-0085 D3 site 4 re-validates) but is more surface than the first
  use needs, and the reference host's default level is `conditional`. Lifting the refusal is
  additive — no conformant guest can depend on it — and is left for a write-intent journal, as
  `set-at-if`'s is.
- **Runs in the worker under `RESTACT_ISOLATION=process`, like `set-at`.** It is a store write,
  not a credentialed egress; `ExecCtx` is constructed identically in parent and worker
  (ADR-0085 D1), so no `typed-call-unavailable-under-isolation` refusal applies. The acceptance suite
  pins this.

### D7 — Discovery: the token is advertised when, and only when, a call can succeed

`object-create-private` is pushed into `service.features` iff the host links the function
**and** prefix inheritance is enabled (`ExecCtx::policy_inheritance` / `AppState`'s mirror), and
is withdrawn at the `atomic-invocation` level (D6). This departs from a bare "advertised iff
linked" rule — the `object-self-path` shape — because on an inheritance-off host
`nearest_marked_anchor` never returns and *every* call refuses `Ok(false)`; a token advertising a
function that can never succeed violates the registry's *"one token names one
independently-observable behavior."* The conditional push is `governed-creation`'s existing
shape (`discovery.rs`, pushed when its gate is on).

Two gates read the token, and the difference between verb kinds is the ADR-0095 D4 one:

- **Wasm-component verbs**: a component importing `create-private` on a host that does not
  advertise the token is refused at upload, `disallowed-import` (the deploy-time gate reads the
  same predicate the discovery push reads, so the two cannot drift — the
  `egress::llm_connector_available` idiom).
- **Scripting-tier verbs**: the js-runner links `obj.createPrivate` unconditionally (a runner has
  no per-host link step), so on a token-less host the call exists and the **host** answers a
  call-time `unsupported-feature` (501) **before any store read** — never a link failure, never
  a script-error 500, and never the D2 `forbidden` (which would be truthful but not
  discoverable). Only an *older* host shipping an older vendored runner lacks the global (a
  `ReferenceError` in the verb). Both codes are existing taxonomy entries; this ADR registers no
  new `restact_code`.

The reader that matters is the embedder's **seed**, not a generic client: a seed deploys a verb using the function only when the token is present; absent, the verb is not
deployed and the surface stays inert — never a verb that 501s at first use. Nothing in a
generic client calls the function, so no client change is implied.

### D8 — Attribution: the host records nothing about the invoker, by design

The write is attributed to the frame's principal — `$owner` = the switched owner — and the host
records nothing about who triggered the verb (`owner: alice` for a
bob-triggered create). This ADR adds **no host stamp**: `identity.invoker()` (feature
`identity-invoker`, ADR-0084) is a *guest* facility under a deploy-time grant, and a verb that
wants an audit trail stores the invoker as an ordinary data property in the same creating pass
(an ordinary `principal` property), reading it from `caller.invoker()` when deployed
`&invoker=1`. Cost, stated: the audit trail depends on verb discipline, not the host. D10's
embedder-side guard requiring `invoker=1` on every deploy line that uses the capability at least
makes the fact *available* to the verb; it cannot make the verb write it.

### D9 — Byte-identical surfaces (conjunct (c), the pin)

- `is_reserved_property` is unchanged, and so are all four verb-reachable `$`-name refusals:
  `object_set_at`, `object_set_at_if`, `buffered_prop_write_check` and `buffer_foreign_set`. The
  same three probes (`setAt`/`setAtIf`/bound `set` of `$policy`) keep returning the same 403 with
  the same `detail`.
- The read side is unchanged: a verb still cannot read `$policy` or `$owner`.
- The data plane is unchanged: `check_object_write`, both manage-tightening checks (ADR-0062
  Q3, ADR-0064), ADR-0085's three-way rule and its branch-3 message, CAS
  ordering, `?meta=policy` output.
- ADR-0085 D3's (a verb cannot create an object at an ungoverned path) holds by D2's
  `Ok(false)` refusal — the self-anchoring branch stays structurally unavailable to a verb. The
  ungoverned-creation refusal is preserved, not reopened through a verb.
- **Token absent** (inheritance off, or the level is `atomic-invocation`): discovery output is
  byte-identical except for the token's absence, and the only new observable is the D7 refusal
  of a call no conformant verb makes without the token.

### D10 — Embedder guard (conjunct (f)) — a SHOULD, not enforced by the host

A host cannot know an embedder's deploy discipline, and should not try. The capability functions
only in a `runs_as=owner` frame, so an embedder SHOULD deploy a verb that uses it only with
`runs_as=owner&invoker=1` and an `execute` policy narrower than `public`. The `invoker=1`
requirement lets the verb record the invoker (D8); the narrow `execute` bounds the residuals below.
Nothing in this repo enforces it.

## What is NOT asked

- **No verb-supplied `$policy` string** — not as a second argument, not as a later default. The
  price is stated under Alternatives (the cost of the no-policy-text rule): anything outside the template stays a
  client `PUT` by the owner, or a later, separately-gated ask.
- **No relaxation of `set`/`set-at`/`set-at-if`'s reserved-name refusal**, at any tier, in any
  frame (D9).
- **No rewrite path.** The function never touches an existing object or an existing `$policy`;
  the marked-self rewrite rule (ADR-0064) is out of scope.
- **No change to manage-tightening** (ADR-0062 Q3, ADR-0064): the writer *is* the anchor's owner,
  so the function is an instance of the manage rule, not an exception to it — Appendix A adds one
  clarifying sentence to the draft saying exactly that.
- **No change to `governed-creation`'s normative admission text** (surface 3 below).
- **No host-recorded invoker** (D8).
- **No new `restact_code`**; no new env flag; no store-format or wire-format change.
- **No buffered form under `atomic-invocation`** (D6) — additive later if a journal arrives.

## Residual risk, stated

- **B0 bounds the *audience*, never the *source*.** The frame reads as the verb's owner, so the
  content the verb writes into the new record may come from any object that owner can read —
  including a different anchor with a disjoint audience. Owner alice holds `ws/A`
  (`read:[owner, sub:bob]`) and `ws/B` (`read:[owner, sub:mallory]`) and deploys one elevated verb
  whose route spans both; mallory calls it with a path under `ws/B` and `S = mallory` (B0 passes),
  and `ws/A`'s content lands where mallory reads it. Only the verb's own code and its `execute`
  list stand between those two anchors. This is why D10 says an embedder SHOULD require an `execute` narrower
  than `public`, and why a `runs_as=owner` verb whose `execute` admits an untrusted subject should not gain
  a new authority-bearing import, here as for `llm`.
- **Prefix capture** (D5 cost (ii)) and **no bulk revocation** (D5 cost (iii)).
- **Two point-in-time reads** (D3's prefix scan, D5's anchor read) — both pre-existing window
  classes, neither widened, neither closed.
- **An existence oracle to the real caller of a switched frame.** D3's `already exists` and
  `has descendants` refusals are `forbidden` with a message naming the reason, and they reach the
  verb — and, if the verb relays them, the real caller, who may not be able to read the path. A
  caller-influenced `path` therefore lets an execute-admitted caller learn whether a path under
  the owner's anchor holds data or children — a channel the anchor's read policy closes on the
  data plane (rule 5's not-found arm exists for exactly this). The host cannot close it without a
  not-found arm keyed on the *real* caller, whom D2 and D8 deliberately never consult; it is a
  cost of the elevated frame, bounded by the `execute` list and by the verb's own error handling,
  and it is why D10 says an embedder SHOULD require an `execute` narrower than `public`.
- **On an anonymous-open host** the anchor owner is `anonymous`, `Subject::Owner` matches the
  anonymous principal, and a `sub:` matcher matches no one — so an anonymous verb can plant
  owner-only marked records under anonymous-owned anchors. Every caller on such a host is already
  the same principal with the same rights, so nothing is widened; stated so nobody reads
  "private" as meaningful there.
- **The audit trail is the verb's** (D8).

## Alternatives considered

- **Surface 1 — relax `set-at`'s `$`-refusal for a switched frame** (edit the draft's §Object
  Data Access `set-at` bullet and the WIT comment to admit `$policy`). Smallest text diff, no new
  function, the JS surface already exists. Rejected: it makes `$policy` a **verb-supplied
  string** — the larger ask (b) declines; it changes `is_reserved_property`'s four verb-reachable
  call sites, breaking conjunct (c) and ADR-0062 R2's *"at any tier"*; `set-at-if` and bound `set`
  need the same relaxation or an asymmetry; and there is **no discovery token** for a behaviour
  change on an existing method — a verb relying on it silently 403s on an older host, and every
  reviewer's standing assumption ("a verb cannot touch `$`-names") dies.
- **Surface 3 — change `governed-creation`'s normative admission**: an implicit host-templated
  plant on every create from a switched frame under a governed anchor. No guest surface at all.
  Rejected: **implicit** — every existing elevated verb's creates change behaviour (rows
  that other principals read would be born private-to-invoker), or an opt-in marker has to be smuggled through guest data — a
  reserved-name convention in untrusted strings, the hazard (c) exists to avoid. And
  `governed-creation`'s contract is client-observable, so the registry's own rule (*"a feature
  whose contract changes incompatibly takes a NEW token"*) forces a new token anyway — surface 2
  with worse ergonomics.
- **Surface 4 — a host-native action in an embedder's binary**, planting the template
  through the host's own write core. Zero spec change. Rejected: not the standard (works only on
  one embedding); a work-selecting payload in a native route; a second copy of the manage gate
  inside the TCB; reachable from a verb only through `compose`, adding a third principal hop.
- **A verb-supplied `$policy` string under a validator** (`create-with-policy(path, policy-json)`).
  Would admit what the template cannot: a two-party object (a DM thread readable by X *and* Y), a
  `role:`/`group:` grant, a grant the anchor's lists lack, an unmarked record, an explicit `delete`
  grant. The price today: a new untrusted-input interpreter on the TCB side — policy JSON authored
  by guest code — reachable by every execute-admitted caller of a buggy elevated verb, with
  `read:[public]` as the worst output — the exact "un-private a child" ADR-0062 Q3 exists to
  prevent. The template bounds the worst case to "a new object private to the owner and one
  admitted subject". That bound is the reason to decline; the string stays a later, separately
  tokened ask, with a host-side validator that at minimum forbids `public`.
- **B1 — the verb names any subject**, host-validated as a bare id only. Admits the owner
  provisioning for a not-yet-named principal and schedule-fired turns (whose invoker is the
  registrant). Rejected as the default: it makes the record's audience exceed the anchor's — a
  principal who need not be a member at all — which is new authority no verb-reachable path grants
  today, and the exposed callers are concrete (`runs_as=owner` verbs whose `execute` admits an agent
  subject). Available as a later amendment if the "member the owner did
  not provision" case outweighs the channel.
- **B2 — the host derives the subject from the frame originator**, the verb passes nothing.
  Strictly narrower than B1; loses the owner-for-a-third-party shape; undefined for a turn with
  no distinct originator. Recorded as the fallback if B0 proves too narrow in practice.
- **B0 as a literal string match** (`"sub:<S>"` must appear verbatim in the anchor's stored
  list). Simpler to state. Rejected for the cliff it produces: an anchor with `read:[public]` —
  which already lets everyone read — would refuse every subject, and an anchor whose owner is `S`
  would refuse the owner; both are cases the bound "never exceed the anchor's audience" plainly
  admits. The evaluation form (D5) reuses the existing matcher code and adds no interpreter.
- **An unmarked template.** No prefix capture, and the outer anchor's later narrowing would reach
  the new object. Rejected because it does not deliver the product need (a per-subject subtree)
  — the defect returns one level down — and because a verb cannot compensate: it has no way to
  policy the children either.
- **An `$owner`-keyed existence test** (reuse `check_creation_gate`'s notion). Rejected — the
  bound `obj.set` hole (D3 test 1).
- **A frame-kind check** (admit only in a switched frame). Rejected (D2): adds a concept for no
  authority gain; the principal-based gate is already exactly as strict as the data plane.
- **Buffer the plant under `atomic-invocation`.** Implementable via the commit-time
  re-validation ADR-0085 site 4 already does. Deferred (D6): more surface than the first use
  needs; the `object-cas` precedent is the honest v1.
- **A new `restact_code`** (`create-private-refused`, or a per-reason family). Rejected: every
  refusal here is an existing condition — `forbidden` (authorization and existence, with a message
  naming the reason), `invalid-input`, `forbidden-side-effect`, `unsupported-feature`,
  `unsupported-consistency`. New codes buy nothing a message does not.
- **Advertise the token whenever the function is linked** (the `object-self-path` shape).
  Rejected (D7): on an inheritance-off host the function can never succeed.
- **Do nothing.** Defensible: owner-provisioned privacy works for single-operator deployments.
  Rejected because multi-user pilots hit the dead end with no in-app fix, and every downstream
  workaround is a copy of the manage gate somewhere it does not belong.

## Consequences

- **Additive everywhere.** `world.wit` byte-unchanged; existing components link and behave
  identically; the js-runner globals are a superset; a host omitting the token stays conformant.
- **The first guest-visible policy-writing surface exists** — and it writes no guest text. Every
  reviewer's assumption "a verb cannot touch `$`-names" narrows to "a verb cannot *write policy
  text*; one host-templated creation function exists." On acceptance ADR-0062 R2 and ADR-0085 D3
  are amended to say exactly that (see "On acceptance").
- **Implementation surface:** the WIT function; `ExecCtx::object_create_private` composing
  `authorize_policy_write`, the two D3 tests, `check_creation_gate` and
  `write_object_props_pre` under the existing lock, with the D2 `Ok(false)` refusal **in the
  function itself, ahead of the write core** (handing the record to `write_object_props_pre` would
  admit an ungoverned path as an ADR-0085 branch-2 self-anchoring create); a js-runner global and a
  real `js_runner.wasm` rebuild; the conditional discovery push and its shared deploy-gate
  predicate; the `atomic-invocation` refusal and token withdrawal; the `unsupported-feature`
  pre-check; and the spec deltas in Appendix A.
- **A cost the host must price at implementation: the prefix scan.** D3 test 2 asks "does any
  stored key exist under `<path>/`". The store's listing primitive today is `list_objects()`
  (every path); a full scan under the target lock on every call is O(store). The implementing
  change should add a bounded prefix-existence primitive to the store trait (a directory-exists
  check on the filesystem backend; a `LIKE '<prefix>/%' LIMIT 1` on PostgreSQL) rather than
  filter the full listing. Recorded here so the cost is a design input, not a surprise.
- **WIT growth costs linkability against older hosts**, which is what the token exists to let a
  client detect before deploying.
- **Embedders gain run-time per-user privacy** under an existing anchor discipline, at the price
  of D10's guard and D5's three costs.

## Testing

Acceptance is host in-crate tests plus HS256 HTTP tests and a black-box script over both
consistency levels and `RESTACT_ISOLATION=process`. The cases that matter: an existing object with
data and no `$owner` refuses (the falsifying input for an `$owner`-keyed test); an interior path
with a populated descendant refuses and leaves the outer anchor resolving; an ungoverned path
refuses with and without `governed-creation`; the B0 matrix (neither grant admitted refuses,
write-only admits write not read, `public` admits, `role:` never); the four `$`-name refusals stay
byte-identical; an owner-triggered and a non-owner-triggered call produce identical records. No
conformance case: exercising the binding requires deploying a verb, and the conformance suite cannot
assume a scripting tier (the ADR-0061/0071/0080 reasoning).

## Open design choices

1. **B0's evaluation form (D5)** — this ADR reads "the anchor names the subject" as "the anchor's
   stored list *admits* a subject-only principal for `S`" (so `public` admits; `role:` does not).
   The bound's wording does not settle this reading; if the literal string match is
   preferred, D5 shrinks to one sentence and the `public`-anchor cliff is accepted knowingly.
2. **`atomic-invocation` disposition (D6)** — refuse-and-withdraw (this draft, the `object-cas`
   precedent) vs. buffer-and-revalidate now.
3. **Token placement** — deferred to the implementing change: this record is docs-only, so the
   `object-create-private` registry row (A.4), the OpenAPI enum entry (A.6) and its two vendored
   copies land with the host PR rather than here, where a row for a function no host links would
   contradict the registry's own "in service" definition. When they land, the expectation is the
   Registered table as `provisional` (the ADR-0087/0092/0093/0094/0095 precedent); the Reserved table is the
   alternative until the host advertises it.
4. **The prefix-existence primitive** — a new store-trait method (the recommendation) vs.
   a filtered `list_objects()` accepted as O(store) for v1.

## On acceptance

Two accepted records are amended when this ADR is accepted and implemented; until then both stand
as written and nothing below applies.

**ADR-0062 R2.** R2 says verbs *"remain forbidden to write `$policy` at any tier (`set`/`set-at` reject
`$`-names)"* and that *"all `$policy` writes stay client-side authenticated `PUT`s"*, and ends
*"(ADR-0099, proposed, would amend R2 on acceptance.)"*. It is
amended to read:

> Verbs remain forbidden to write `$policy` **text** at any tier: `set`/`set-at`/`set-at-if`
> reject `$`-names byte-identically, as before. One host-templated creation function,
> `object.create-private` (feature `object-create-private`, ADR-0099), lets a verb whose
> runs-as-caller principal **owns the governing anchor** create a non-existent object born with a
> **host-authored**, marked record admitting `owner` and at most one subject the anchor itself
> already admits for that grant. The verb supplies no policy text, an ungoverned path refuses, and
> an existing object is never re-policied. Every other `$policy` write stays a client-side
> authenticated `PUT`.

What does not move: the manage-tightening rule (the function is admitted only to the anchor's
owner, so it is an instance of the rule, not an exception), DECIDE = alpha, rule 5, the resolution
ladder, and the retroactivity residual. The function adds a run-time path for per-subject subtrees
under an owned anchor and nothing else.

**ADR-0085 D3.** D3 opens *"Verbs stay policy-blind (R2): no WIT, js-runner or capability
change."* ADR-0099 is that change, so the opening is amended to read:

> Verbs cannot write `$policy` text (ADR-0062 R2 as amended by ADR-0099); ADR-0085 itself asked for
> no WIT, js-runner, or capability change. ADR-0099 added one host-templated creation function,
> `object.create-private`, under its own token.

The sentence that carries D3's weight is unchanged and is made true by the function's own gate:
a verb *"cannot create an object at an ungoverned path: the self-anchoring branch is structurally
unavailable to it, so branch 3 refuses."* `create-private` refuses whenever no marked anchor
governs the path (`nearest_marked_anchor` is `None`) **before**
`check_creation_gate` runs, so it never reaches branch 2. The six call sites enumerated in D3 keep
their `incoming_has_policy` values: the function adds no site. It is another caller of site 1's
shared write core (`write_object_props_pre`), passing a host-built record exactly as
`budget::birth_row` does today. Site 1's rationale (*"the only one where `true` can come from a
client"*) is refreshed: a `true` there implies a client `PUT` or a host-built template
(`budget::birth_row` since ADR-0095, `create-private` under ADR-0099), never a verb-authored
string. The D2 boot interlock's reasoning (with inheritance off, every verb-driven create refuses)
is untouched: on such a host the function is not advertised and refuses `unsupported-feature`.

## Appendix A — spec-text deltas for the implementing change (lift verbatim)

The implementing PR carries these alongside the code. Each is additive; no existing sentence is
removed or altered except where a list is extended.

**A.1 Objects draft §Object Data Access** — a new bullet, placed after
the `set-at-if`/`query` material and before the closing "Access is evaluated against the
**runs-as-caller** principal" paragraph:

> * `create-private(path, subject) -> result<_, error>` creates an object at `path` born with a
>   **host-authored** `$policy` (OPTIONAL feature, token `object-create-private`; available only
>   on a server that also supports prefix inheritance, {{object-policy-inheritance}}). The verb
>   supplies no policy text: the server MUST build the record from a fixed template — `read` and
>   `write` each admit `owner`, plus `sub:<subject>` only where the governing anchor's own stored
>   policy for that same grant admits a principal whose sole attribute is that subject; `delete`
>   admits `owner` only; `inherit: true` — so the record's audience can never exceed the
>   anchor's, and `public` and every non-`sub:` matcher are inexpressible. A server MUST refuse
>   the call, writing nothing, unless **all** of: a governing anchor reaches `path`; the
>   runs-as-caller principal is that anchor's owner (this is the descendant-policy **manage** act
>   of {{object-policy-inheritance}}, not an exception to it); `path` holds no stored data and no
>   stored object exists beneath `path`; the anchor's `write` policy admits the create (the
>   creation rule, its not-found/forbidden split unchanged); and the anchor admits `subject` for
>   at least one grant (a `subject` of none, or the principal's own subject, yields the owner-only
>   record). `subject`, when present, MUST be a bare subject identifier — non-empty, with no
>   leading or trailing whitespace, no control characters, and within the host's existing subject
>   length cap — and a server MUST refuse anything else with `invalid-input`, writing nothing; the server itself prefixes `sub:` when forming
>   the matcher, so no other matcher kind is expressible. The authorizing identity MUST be the
>   runs-as-caller principal alone — never the real caller of a runs-as-owner invocation; the
>   `path` and `subject` arguments select the target and the named grant and MUST confer no
>   authority that principal lacks. The call is an
>   effect (a `function` verb MUST NOT make it), MUST be refused with `unsupported-consistency`
>   inside an `atomic-invocation` frame (the token withdrawn at that level), and MUST be refused
>   with `unsupported-feature` where the token is not advertised. It never modifies an existing
>   object or an existing `$policy`; `set`/`set-at`/`set-at-if` continue to refuse the reserved
>   namespaces unchanged.

**A.2 Objects draft, §Prefix-inherited object policy** — one clarifying sentence appended at the
end of the paragraph that begins "Under a governing anchor the effective policy governs
descendants **absolutely**" (after its closing "…including an `inherit` marker if present)."),
so the paragraph boundary is preserved:

> A server offering `create-private` ({{object-data}}) applies the same manage rule to it — the
> function is admitted only to the anchor's owner — so a verb-initiated templated creation is an
> instance of descendant-policy management, never an exception to it.

**A.3 same draft, the WIT appendix's `object` bullet** — the list of separately-advertised
methods gains one entry:

> * `object` — the object-data capability (feature `object-data-access`, gated):
>   `get`/`set`/`get-at`/`set-at`/`shape`/`shape-at`, plus the separately-advertised
>   `set-at-if` (feature `object-cas`), `query` (feature `verb-object-query`), `path` (feature
>   `object-self-path`) and `create-private` (feature `object-create-private`) ({{object-data}}).

**A.4 `spec/registries/feature-tokens.md`** — one row in the Registered table, after
`object-self-path`:

> | `object-create-private` | The `object` capability additionally exposes `create-private`: a verb whose runs-as-caller principal owns the governing anchor may create a non-existent object born with a **host-templated**, marked `$policy` admitting `owner` and at most one subject the anchor itself already admits for that grant; the verb supplies no policy text, an ungoverned path refuses, and an existing object is never re-policied. Advertised only alongside `object-policy-inheritance` and withdrawn at the `atomic-invocation` level. | provisional | draft §Object Data Access; [ADR-0099](../decisions/0099-object-create-private.md) |

**A.5 `spec/registries/capability-interfaces.md`** — the `rest-act:plugin/object` row's
"Authority granted" cell gains, after the `path` clause and before "— ACL- and scope-aware":

> , and **create a non-existent object born with a host-templated, marked `$policy` (`create-private` — admitted only when the runs-as-caller principal owns the governing anchor; the record admits `owner` and at most one subject the anchor already admits for that grant; no guest policy text; ADR-0099, feature `object-create-private`)**

and its trailing citation list gains `ADR-0099`.

**A.6 `openapi/x-restact-extension.schema.json`** — the `featureToken` enum gains one entry
(appended to the enum's list), then `make plugins-sync` refreshes the two vendored
copies under `plugins/`:

> `"object-create-private"`

**A.7 `wit/object.wit`** — the function and doc comment given in D1, inserted after `set-at-if`
and before `record object-shape`. `world.wit` is untouched.

## References

- [ADR-0062](0062-prefix-inherited-object-policy.md) — anchors, the resolution ladder, rule 5,
  manage-tightening (Q3), **R2** (narrowed on acceptance);
  [ADR-0064](0064-manage-gated-anchor-policy-rewrite.md) — the anchor-self rewrite gate this
  function never reaches; [ADR-0085](0085-governed-creation-gate.md) — governed creation, **D3**
  (narrowed on acceptance), D1's parent/worker argument;
  [ADR-0031](0031-object-policy-inheritance-accessors.md) — the `$policy` record and its defaults;
  [ADR-0034](0034-object-ownership-transfer-and-raw-policy.md) — the `$owner` subject grammar D5
  mirrors (ADR-0111 fixed ownership, so no transfer exists); [ADR-0044](0044-runs-as-owner.md) — the switched frame (Decision, mechanics 2–3: the
  owning-subject-only principal that threads the subtree); [ADR-0084](0084-identity-invoker.md) —
  `identity.invoker()`, the guest-side attribution D8 relies on;
  [ADR-0061](0061-atomic-conditional-writes-and-cas.md), [ADR-0071](0071-verb-object-query.md),
  [ADR-0080](0080-verb-self-path.md) — the new-method-under-its-own-token precedents;
  [ADR-0046](0046-atomic-invocation-consistency.md) — the refuse-and-withdraw
  disposition D6 copies; [ADR-0087](0087-secrets-backend-and-mediated-mount.md) D6/R4 and
  [ADR-0095](0095-typed-connectors-llm.md) D6 — the two host-authored birth-policy precedents;
  ADR-0095 D4 — the purity rule and the wasm-vs-scripting deploy-gate split D6/D7 follow;
  [ADR-0013](0013-consistency-and-transactions.md) / [ADR-0015](0015-conformance-minimal-core.md) —
  advertise-don't-mandate.

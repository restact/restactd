# ADR-0099 — Host-templated private creation from an elevated verb (`object.create-private`, feature `object-create-private`)

- Status: proposed
- Date: 2026-09-08
- Feature token: `object-create-private`
- Env flag: none of its own. The function needs governing anchors to exist, so it is in service —
  and its token advertised — only on a host with `RESTACT_POLICY_INHERITANCE=1`
  ([ADR-0062](0062-prefix-inherited-object-policy.md)); see D7.

## Context

This is an incoming ask from the downstream consumer (`cognitivegears/tabularasa`), filed as that
repo's `docs/notes/policy-from-verb-spec-ask-2026-09.md` (2026-09-08) under its own rule that a
change to the REST/ACT standard is presented to its owner before any upstream record is drafted.
Its owner (Chris) ruled on 2026-09-08 to open the standard change **exactly as that note's §5
surface 2 recommends** — a new host-templated `object` function under its own feature token,
additive within `rest-act:plugin@0.1.0` — with three sub-rulings this ADR carries: the subject
source is the note's **B0** (the host constrains every grant to the governing anchor's existing
audience), the template is **marked** (`inherit: true`), and the consumer-side lint rule is taken
**as amended** (its polarity inverted — see D10). Names were left to this ADR.

### The product failure

The consumer's second AppBench round (three applications built and reviewed end to end,
`docs/benchmarks/appbench/runs/2026-09-03-lessons-learned.md` §2 item 2 in that repo, graded
**Blocker, host**): *"A verb may not write `$policy`, so per-user privacy cannot be created at run
time and must be owner-provisioned before anyone acts. A principal the owner has not provisioned
can never be a drawer / have a conversation, with no in-app path to fix it."* Three pilots hit it.
The shape every one of them wanted is the same: an application's own elevated verb, acting as the
workspace owner, creates a per-member subtree (a drawer, a conversation) that only the owner and
that member can see — at the moment the member first acts, not at provisioning time.

### The refusal is a design, and this ADR records where it lives

The refusal is not a defect. [ADR-0062](0062-prefix-inherited-object-policy.md) R2 (2026-07-20):
*"Verbs remain forbidden to write `$policy` at any tier (`set-at`/`set` reject `$`-names, as
before). All `$policy` writes stay client-side authenticated `PUT`s."* Restated by
[ADR-0085](0085-governed-creation-gate.md) D3: *"Verbs stay policy-blind (R2 untouched — this ADR
asks for **no** WIT, js-runner, or capability change)."* No guest-visible policy-writing surface
has ever existed; this ADR proposes the first, and deliberately the narrowest one that closes the
failure.

### The measured baseline (the consumer's transcript, 2026-09-08, at pin `76734ec5`)

The consumer measured the refusal live rather than reading it: a scratch auth-on host at pin
`76734ec5` with `RESTACT_POLICY_INHERITANCE=1`, `RESTACT_GOVERNED_CREATION=1`,
`RESTACT_OBJECT_BINDING=strict`, `RESTACT_CONSISTENCY=conditional`, in-process isolation, demo
users `alice`/`bob`. `alice` PUTs a **marked** anchor `lab` — `$policy {read:[owner,sub:bob],
write:[owner,sub:bob], delete:[owner], inherit:true}` — and deploys five one-function action verbs
at `lab:probe*` with `?runs_as=owner`, each with `execute: ["owner","sub:bob"]`. Every probe
therefore runs in a frame whose principal is **alice's subject**, whoever triggered it. The
verbatim result table, reproduced from the note's §2:

| Probe (verb-API call in the switched frame) | Triggered by | HTTP | `restact_code` | `detail` (verbatim) |
|---|---|---|---|---|
| `obj.setAt("lab/child-setat", "$policy", …)` — create a child with its own policy | alice, then bob | **403** | `forbidden` | `'$policy' is a reserved system field` |
| `obj.setAtIf("lab/child-setatif", "$policy", …, null)` — the CAS/create-if-absent form | alice, then bob | **403** | `forbidden` | `'$policy' is a reserved system field` |
| `obj.set("$policy", …)` — the bound-object property write | alice, then bob | **403** | `forbidden` | `'$policy' is a reserved system field` |
| `obj.setAt("lab/child-caught3", "$owner", "bob")` — the other client-writable reserved field | alice, then bob | caught in-verb | `forbidden` | `'$owner' is a reserved system field` |
| `obj.getAt("lab","$policy")`, `obj.get("$policy")`, `obj.getAt("lab","$owner")` — the read side | alice, then bob | — | — | all `undefined` |

Nothing was written (`GET lab/child-setat` → 404). The **control** in the same run is the measured
fact D2 and D8 rest on: `bob` triggers `lab:probeControl`, which does
`obj.setAt("lab/child-ctl","title",…)` → 200, and `GET lab/child-ctl?meta=policy` →
`{"owner":"alice","source":"lab",…}` — the frame *can* create, the object is born governed by the
anchor, and it is **owned by alice, the switched principal, not by bob who triggered it**. The
data-plane contrast in the same run: alice `PUT lab/dp-owner {$policy…}` → 204 (anchor owner,
manage gate passes); bob `PUT lab/dp-bob {$policy…}` → 403 `writing '$policy' on 'lab/dp-bob'
requires the owner of governing anchor 'lab'`; bob `PUT zzz/never/seen` → 403 `creating
'zzz/never/seen' requires a governing anchor or a '$policy' in the creating write` (ADR-0085
branch 3); bob `PUT zzz/self/anchored {$policy…}` → 204 (self-anchoring).

Which host check produced each refusal, matched by entry point at pin `76734ec5` (the message is
identical at every site, so the entry identifies the site):

| Verb API | Refusal site (`host/src/…`) |
|---|---|
| `obj.setAt` (foreign path, `conditional`) | `wasm_exec/data.rs:1633`, `ExecCtx::object_set_at` — `if is_reserved_property(name) { return Err(InvokeError::Forbidden(…)) }` |
| `obj.setAt` (foreign path, `atomic-invocation`) — read at source, not measured | `wasm_exec.rs:1145`, `HostState::buffer_foreign_set` — the same check at buffer time (ADR-0085 D3 site 5) |
| `obj.setAtIf` | `wasm_exec/data.rs:1682`, `ExecCtx::object_set_at_if` — the same check |
| `obj.set` (bound) | `wasm_exec/data.rs:1555`, `ExecCtx::buffered_prop_write_check` — the same check |
| the predicate | `wasm_exec/props.rs:29`, `is_reserved_property(name) = name.starts_with('$')` |

The one place a `$policy` **is** admitted is `check_object_write`'s `$policy` arm
(`data.rs:2151`, `if is_reserved_property(name) && name != "$policy"`). The function itself is
verb-reachable — the buffered bound-`set` commit and the atomic commit both call it
(`wasm_exec.rs:898`, `:1211`, with `policy_write_authorized: false`) — but that arm runs only for
a `$policy` key in `incoming`, which every verb-API entry has already refused before the core runs;
the keys that reach it come from the data plane and from two host-internal templated writers —
`budget::birth_row` (`budget.rs:899`, the ADR-0095 ledger row, `inherit: false`) and the secrets
mount's `birth_policy_json()` (`secrets.rs:605`, owner-only, unmarked; ADR-0087 D6/R4). Only the
`$policy`-admitting arm is verb-unreachable, not the function. Those two writers are the **host-authored
idiom** this ADR generalizes into one guest-callable function: the host writes the record, the
guest supplies no policy text.

What the transcript did not show, so nobody over-reads it: `RESTACT_ISOLATION=process` and the
`atomic-invocation` level were not exercised (the refusal sits in `ExecCtx`, which parent and
worker construct identically — ADR-0085 D1's argument — but that is inference, not measurement);
the descriptor's `runsAs:"owner"` field was not read back (the deploy's 201 and the alice-owned
control child are the load-bearing evidence).

### The design line the consumer's owner set (six conjuncts, Tier 3.1)

Verbatim intent, each mapped to the decision that carries it: **(a)** creation-time only — the
object must not exist and nothing is ever re-policied (D3); **(b)** host-templated by default —
the verb names at most a subject (D5); **(c)** a distinct function under its own token, never a
relaxation of `set`/`set-at`'s reserved-name refusal (D1, D9); **(d)** in the verb frame the manage
authority is necessary — no `check_object_write` fallback, and an ungoverned path refuses (D2);
**(e)** the invoking caller is never consulted by the authorization gate (D2, D8); **(f)** the
consumer-side guards land with the first adoption, as amended (D10).

## Decision

### D1 — One additive function on the `object` interface, under its own token

`wit/object.wit`'s `object` interface gains one function, in the same package version, exactly as
`set-at-if` (ADR-0061), `query` (ADR-0071) and `path` (ADR-0080) did. The frozen worlds in
`world.wit` are untouched. Draft §The guest contract (WIT) is the governing rule: *"An existing
interface MAY equally gain a NEW method … provided the new method is bound to its own feature
token."* The consumer's backlog priced this as *"bumping the frozen `rest-act:plugin@0.1.0`
world"*; it is not — the note corrected that pricing, and this ADR concurs.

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
the consumer's CAS loops already parse for `precondition-failed`). The verb then writes data into
the new object with `set-at` as today; the owner is in `write`.

**Names, settled.** `create-private` / `obj.createPrivate` / token `object-create-private`. The
name says what the record buys — an object private to the owner and at most one named subject —
rather than how (`create-governed`, `create-anchored` describe every governed create;
`create-with-subject` names the argument, not the effect; `create-scoped` collides with OAuth
scope vocabulary the policy grammar already uses). Recorded as a settled choice, not an open
question.

### D2 — Who may call it: the authorizing identity is the frame's principal, which must own the governing anchor

Admission is the **existing manage-authority decision**, made necessary (conjunct (d)):
`ExecCtx::authorize_governed_policy_write(path, principal)` (`data.rs:1951`) must return
`Ok(true)` — a marked anchor governs `path` **and** the frame's principal matches that anchor's
`$owner` (through `Subject::Owner`, so the anonymous-owner case behaves as everywhere else).

- `Ok(false)` — no marked anchor governs the path — **refuses** `forbidden`, message
  `creating '<path>' with a policy from a verb requires a governing anchor`. This is the line
  that keeps ADR-0085 D3's *"a verb can never create an object at an ungoverned path"* true and
  the consumer's closed residual D-440 closed: the function never reaches
  `check_creation_gate`'s self-anchoring branch, because it refuses first. On a host without
  `governed-creation`, the same refusal applies — the function does not fall back to
  first-writer-owns at an ungoverned path.
- `Err` — an anchor someone else owns — surfaces the **existing** message unchanged: `writing
  '$policy' on '<path>' requires the owner of governing anchor '<anchor>'`.

Why the data plane's admission must not be copied: `check_object_write`'s effective admission for
`$policy` is `(name == "$policy" && policy_write_authorized) || object_owner.is_none() ||
effective.allows_write(principal)` (`data.rs:2151-2175`). In the data plane the principal is the
authenticated client, so "the anchor's `write` admits me" is the right bar. In a `runs_as=owner`
frame the principal is the anchor owner (in every consumer shape the verb's deployer owns the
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
real caller's identity, roles, groups and claims never enter the decision — the measured control
(alice owns what bob triggered) is exactly this. The absolute is scoped to **identity**: the
`path` and `subject` arguments are input, caller-influenced or not, and they do decide the
*outcome* — which target is tested, which grant is named — but they confer no authority the
frame's principal lacks; every test they select is evaluated against that principal and the
anchor's stored policy alone.

### D3 — Existence: two tests, decided under the target's write lock (conjunct (a), tightened)

Both tests are decided inside `write_object_props_pre`'s existing `with_locks(&[object_path])`
critical section (`data.rs:1045`), against the freshly reloaded attrs — the same place
`was_created` is decided today.

1. **The path holds no stored data.** The notion is `write_object_props_pre`'s `was_created =
   fresh.is_empty()` (`data.rs:1050`), which the host's own comment calls *"the same notion of
   existence the object listing (`GET /v1`) uses"* — **not** `check_creation_gate`'s
   `$owner`-present test (`data.rs:1906-1908`). The difference is a hole: the buffered bound
   `object.set` writes an object's data **without** stamping `$owner` (`wasm_exec.rs:813-826`,
   `stamp_owner: false`), so an object first written that way holds content and no `$owner`. An
   `$owner`-keyed test would let the function plant a marked, restrictive policy on that
   existing content — hiding it from every editor who could read it a moment before. Refused
   `forbidden`, `'<path>' already exists`.
2. **Nothing is stored beneath the path.** No stored key exists under `<path>/` — the same prefix
   notion the object listing uses. The record is marked (D5), so it would govern its whole
   subtree: `nearest_marked_anchor` (`data.rs:1763`) is an ancestor walk resolved on every access
   by `effective_object_policy` (`data.rs:1802`), and the existing test
   `governed_creation_admits_self_anchoring_marked` asserts exactly that becoming (*"ws2 is now an
   anchor"*). An interior path with no attrs of its own but populated children (`ws/A/notes`
   empty; `ws/A/notes/n1…n99` holding other editors' content) is an ordinary state in this store,
   and planting the record there would re-policy every child one segment up — the same hole as
   test 1, one level higher. Refused `forbidden`, `'<path>' has descendants`. After the refusal,
   `nearest_marked_anchor("ws/A/notes/n1")` still resolves to the outer anchor — the acceptance
   test pins that, not merely the 403.

**Never a rewrite.** There is no path by which the function touches an existing `$policy`;
`authorize_marked_self_policy_rewrite` (ADR-0064) is never consulted.

**The window, stated rather than implied.** The lock serializes only the *target* path. The
prefix read in test 2 is therefore point-in-time: a child created by another writer between the
prefix read and the plant is **captured** by the new marked record. This is the same class of
window the data plane's own create-then-govern sequence has today, and distinct from the
anchor-read race in D5's note. The ADR does not claim the scan is atomic over the subtree.

### D4 — Creation admission: rule 5, as for any first write

After D2 admits, `check_creation_gate` (`data.rs:1899`) runs exactly as for any first write under
a governing anchor: the anchor's `write` policy must admit the frame's principal, with the
existing 403/404 oracle split unchanged. An owner who is not in their own anchor's `write` list is
refused here, exactly as their client `PUT` would be. Ordering is D2 → D3 → D4 → the write: the
manage authority is decided before existence so that an unauthorized principal receives the
authorization refusal and never an existence oracle (the same reason `write_object_props_pre`
places the connector birth refusal after its authorization gates, `data.rs:1100-1108`).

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

**B0, interpreted: "the anchor admits S" is an evaluation, not a string match.** The consumer's
ruling words the conjunction as *"read only if the anchor's own stored `read` names the
subject."* This ADR takes *names* to mean *admits*: the anchor's own stored `read` (resp. `write`)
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
produces. Chris's ruling is for B0's *bound* — the record's audience never exceeds the anchor's —
and the evaluation form preserves exactly that bound; it is flagged in Open questions so the
interpretation is not silent.

**Per-grant conjunction, independently.** `read` and `write` are decided separately: an anchor
with `read:[owner], write:[owner, sub:s]` — the drop-box shape — yields a record that lets `s`
write and never read. An `or` over the two lists would let a write-only submitter read content the
frame copies in, which is a widening inside the anchor. A subject the anchor admits for **neither**
grant is refused `forbidden`, `subject '<S>' is not admitted by governing anchor '<anchor>'`.

**Two ruled edges.** `subject = none` yields the owner-only marked record (a private-to-owner
subtree — the secrets mount's `birth_policy_json()` shape, marked). `S` equal to the frame
principal's own subject yields the same owner-only record rather than a redundant `sub:` grant:
`owner` already names them, and a literal `sub:alice` would survive an `$owner` transfer as a stale
grant. This matters in practice because an elevated verb that names `caller.invoker()` is
sometimes triggered by the owner.

**Subject grammar.** `S` is a bare subject id: non-empty, with no leading or trailing whitespace
(the matcher parser trims the whole token *before* splitting off `sub:`, so a trailing space is
silently normalized away while a leading space survives inside the id — `sub: alice` stores a
subject that never matches; in both cases the stored bytes would not say what the caller passed),
free of ASCII control characters, and within the host's existing subject length cap — the same
class of check the data plane applies to a new `$owner` (`data_plane.rs:383`, *"must be a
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
`PolicySource::SelfPolicy`, `data.rs:1807-1815`), so narrowing the anchor later — deprovisioning
a member — reaches **no** object the capability already created for them; each such record must
be rewritten or deleted one by one through the data plane by the owner. The consumer's owner
weighed (ii) and (iii) and chose marked.

**The anchor read is point-in-time.** `authorize_governed_policy_write` and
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
  exactly the `object-cas` disposition (ADR-0046's 2026-08-08 amendment). Reason: D3's two
  existence tests and the plant must be decided as one step against committed state under the
  target lock; a buffered plant would be decided at buffer time and re-validated at commit,
  which is implementable (ADR-0085 D3 site 4 re-validates) but is more surface than the first
  consumer needs, and the reference host's default level is `conditional`. Lifting the refusal is
  additive — no conformant guest can depend on it — and is left for a write-intent journal, as
  `set-at-if`'s is.
- **Runs in the worker under `RESTACT_ISOLATION=process`, like `set-at`.** It is a store write,
  not a credentialed egress; `ExecCtx` is constructed identically in parent and worker
  (ADR-0085 D1), so no `typed-call-unavailable-under-isolation` refusal applies. The transcript
  did not measure this; the acceptance suite does.

### D7 — Discovery: the token is advertised when, and only when, a call can succeed

`object-create-private` is pushed into `service.features` iff the host links the function
**and** prefix inheritance is enabled (`ExecCtx::policy_inheritance` / `AppState`'s mirror), and
is withdrawn at the `atomic-invocation` level (D6). This departs from a bare "advertised iff
linked" rule — the `object-self-path` shape — because on an inheritance-off host
`nearest_marked_anchor` never returns and *every* call refuses `Ok(false)`; a token advertising a
function that can never succeed violates the registry's *"one token names one
independently-observable behavior."* The conditional push is `governed-creation`'s existing
shape (`discovery.rs`, pushed when its gate is on).

Two gates read the token, and the difference between verb kinds is the ADR-0095 D8 one:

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

The consumer-side reader that matters is the **seed**, not the client (its WS5 presence pattern):
a seed deploys a verb using the function only when the token is present; absent, the verb is not
deployed and the surface stays inert — never a verb that 501s at first use. Nothing in a
generic client calls the function, so no client change is implied.

### D8 — Attribution: the host records nothing about the invoker, by design

The write is attributed to the frame's principal — `$owner` = the switched owner — and the host
records nothing about who triggered the verb (the measured control: `owner: alice` for a
bob-triggered create). This ADR adds **no host stamp**: `identity.invoker()` (feature
`identity-invoker`, ADR-0084) is a *guest* facility under a deploy-time grant, and a verb that
wants an audit trail stores the invoker as an ordinary data property in the same creating pass
(the consumer's ledger idiom, `principal`), reading it from `caller.invoker()` when deployed
`&invoker=1`. Cost, stated: the audit trail depends on verb discipline, not the host. D10's
consumer-side lint requiring `invoker=1` on every deploy line that uses the capability at least
makes the fact *available* to the verb; it cannot make the verb write it.

### D9 — Byte-identical surfaces (conjunct (c), the pin)

- `is_reserved_property` (`props.rs:29`) is unchanged, and so are all four verb-reachable
  `$`-name refusals: `object_set_at` (`data.rs:1633`), `object_set_at_if` (`data.rs:1682`),
  `buffered_prop_write_check` (`data.rs:1555`) and `buffer_foreign_set` (`wasm_exec.rs:1145`).
  The consumer's transcript is the before-image; the acceptance suite re-runs the same three
  probes after the change and requires the same three 403s with the same `detail`.
- The read side is unchanged: a verb still cannot read `$policy` or `$owner`.
- The data plane is unchanged: `check_object_write`, both manage-tightening checks (ADR-0062
  Q3, ADR-0064), ADR-0085's three-way rule and its branch-3 message, `$owner` transfer, CAS
  ordering, `?meta=policy` output.
- ADR-0085 D3's *"a verb can never create an object at an ungoverned path"* holds by D2's
  `Ok(false)` refusal — the self-anchoring branch stays structurally unavailable to a verb. The
  consumer's D-440 closure (ungoverned creation refuses) is preserved, not reopened through a verb.
- **Token absent** (inheritance off, or the level is `atomic-invocation`): discovery output is
  byte-identical except for the token's absence, and the only new observable is the D7 refusal
  of a call no conformant verb makes without the token.

### D10 — The consumer's end of the contract (conjunct (f), as amended) — recorded, not this repo's

Stated so the shape is testable end to end, and because the amendment is the ruling this ADR
carries. The consumer's backlog worded (f) as *"refuse a `runs_as=owner` deploy line for a verb
using the capability"*; read literally, that forbids the only frame in which the capability
functions. The consumer's owner approved the **inverted polarity** with the note: its
`scripts/check-verbs-lint.mjs` gains a rule in the shape of its existing D12 lint that **refuses a
seed deploy line for a verb referencing `obj.createPrivate` unless the line carries
`runs_as=owner&invoker=1` and the verb's `execute` policy is narrower than `public`**. The
`invoker=1` requirement is in no conjunct; it is added so the verb can record the invoker (D8).
Also on the consumer's side: a `spec/trust-boundary.md` crossing row for the new guest-visible
policy surface, and a seed-side token gate (D7). All of it lands with the first downstream
adoption; until then no consumer seed deploys such a verb. Nothing in this repo enforces any of
it — a host cannot know a consumer's seed discipline, and should not try.

## What is NOT asked

- **No verb-supplied `$policy` string** — not as a second argument, not as a later default. The
  price is stated under Alternatives (it is the note's §6.6): anything outside the template stays a
  client `PUT` by the owner, or a later, separately-gated ask.
- **No relaxation of `set`/`set-at`/`set-at-if`'s reserved-name refusal**, at any tier, in any
  frame (D9).
- **No rewrite path.** The function never touches an existing object or an existing `$policy`;
  `authorize_marked_self_policy_rewrite` is out of scope.
- **No change to manage-tightening** (ADR-0062 Q3, ADR-0064): the writer *is* the anchor's owner,
  so the function is an instance of the manage rule, not an exception to it — Appendix A adds one
  clarifying sentence to the draft saying exactly that.
- **No change to `governed-creation`'s normative admission text** (surface 3 below).
- **No host-recorded invoker** (D8).
- **No new `restact_code`**; no new env flag; no store-format or wire-format change.
- **No change to the consumer's user-DM design.** Its owner's decision 6 stands: the DM inbox is a
  per-user root the user self-anchors with a client `PUT` under their own bearer, and its
  recipient-readable shapes are outside this template anyway. Migrating it is a design pass nobody
  has asked for.
- **No buffered form under `atomic-invocation`** (D6) — additive later if a journal arrives.

## Residual risk, stated

- **B0 bounds the *audience*, never the *source*.** The frame reads as the verb's owner, so the
  content the verb writes into the new record may come from any object that owner can read —
  including a different anchor with a disjoint audience. Owner alice holds `ws/A`
  (`read:[owner, sub:bob]`) and `ws/B` (`read:[owner, sub:mallory]`) and deploys one elevated verb
  whose route spans both; mallory calls it with a path under `ws/B` and `S = mallory` (B0 passes),
  and `ws/A`'s content lands where mallory reads it. Only the verb's own code and its `execute`
  list stand between those two anchors. This is why D10's lint requires an `execute` narrower
  than `public`, and why the consumer's standing rule that no `runs_as=owner` verb whose `execute`
  admits its *agent* subject may gain a new authority-bearing import applies here as it does to
  `llm`.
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
  and it is why D10's lint requires an `execute` narrower than `public`.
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
  Rejected: **implicit** — every existing elevated verb's creates change behaviour (the
  consumer's outbox and ledger rows would be born private-to-invoker, breaking the agent-readable
  rows its M24a/M24b depend on), or an opt-in marker has to be smuggled through guest data — a
  reserved-name convention in untrusted strings, the hazard (c) exists to avoid. And
  `governed-creation`'s contract is client-observable, so the registry's own rule (*"a feature
  whose contract changes incompatibly takes a NEW token"*) forces a new token anyway — surface 2
  with worse ergonomics.
- **Surface 4 — a consumer host-native action in its embedding binary**, planting the template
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
  today, and the exposed callers are concrete (the consumer names four `runs_as=owner` verbs whose
  `execute` admits its agent subject). Available as a later ruling if the "member the owner did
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
  bound `obj.set` hole (D3 test 1), a falsifying input the consumer found by reading
  `wasm_exec.rs:826`.
- **A frame-kind check** (admit only in a switched frame). Rejected (D2): adds a concept for no
  authority gain; the principal-based gate is already exactly as strict as the data plane.
- **Buffer the plant under `atomic-invocation`.** Implementable via the commit-time
  re-validation ADR-0085 site 4 already does. Deferred (D6): more surface than the first consumer
  needs; the `object-cas` precedent is the honest v1.
- **A new `restact_code`** (`create-private-refused`, or a per-reason family). Rejected: every
  refusal here is an existing condition — `forbidden` (authorization and existence, with a message
  naming the reason), `invalid-input`, `forbidden-side-effect`, `unsupported-feature`,
  `unsupported-consistency`. New codes buy nothing a message does not.
- **Advertise the token whenever the function is linked** (the `object-self-path` shape).
  Rejected (D7): on an inheritance-off host the function can never succeed.
- **Do nothing.** Defensible upstream — the residual is the consumer's, and its own design
  (owner-provisioned privacy) works for single-operator deployments. Rejected by the consumer's
  measurement: three of three multi-user pilots hit the dead end with no in-app fix, and every
  downstream workaround is a copy of the manage gate somewhere it does not belong.

## Consequences if accepted

- **Additive everywhere.** `world.wit` byte-unchanged; existing components link and behave
  identically; the js-runner globals are a superset; a host omitting the token stays conformant.
- **The first guest-visible policy-writing surface exists** — and it writes no guest text. Every
  reviewer's assumption "a verb cannot touch `$`-names" narrows to "a verb cannot *write policy
  text*; one host-templated creation function exists." ADR-0062 R2 and ADR-0085 D3 carry dated
  amendments saying exactly that (appended to those records with this ADR, conditional on its
  acceptance).
- **Implementation surface (this repo):** the WIT function; `ExecCtx::object_create_private`
  composing `authorize_governed_policy_write` + the two D3 tests + `check_creation_gate` +
  `write_object_props_pre`, all under the existing lock — with the D2 `Ok(false)` refusal **in the
  function itself, ahead of the write core**: handing the record to `write_object_props_pre` and
  relying on its own `$policy` handling would admit an ungoverned path as an ADR-0085 branch-2
  self-anchoring create (that core treats `Ok(false)` as "ADR-0031 write-gated `$policy` stands"),
  which is exactly the input Testing item 3 is written to catch; a js-runner global and a **real
  `js_runner.wasm` rebuild** (the ADR-0061/0071/0080 shape, not a no-op — every downstream vendored
  copy resyncs at the rev bump); the conditional discovery push and its shared deploy-gate
  predicate; the `atomic-invocation` refusal and token withdrawal; the `unsupported-feature`
  pre-check; the spec deltas in Appendix A (draft, both registries, the OpenAPI enum and its two
  vendored copies via `make plugins-sync`).
- **A cost the host must price at implementation: the prefix scan.** D3 test 2 asks "does any
  stored key exist under `<path>/`". The store's listing primitive today is `list_objects()`
  (every path); a full scan under the target lock on every call is O(store). The implementing
  change should add a bounded prefix-existence primitive to the store trait (a directory-exists
  check on the filesystem backend; a `LIKE '<prefix>/%' LIMIT 1` on PostgreSQL) rather than
  filter the full listing. Recorded here so the cost is a design input, not a surprise.
- **WIT growth costs linkability against older hosts**, which is what the token exists to let a
  client detect before deploying.
- **The consumer gains run-time per-user privacy** under its existing anchor discipline, at the
  price of D10's guards and D5's three costs.

## Consequences if declined

Also fine, and stated so the record is honest: R2 stands unamended; the consumer's Tier 3.1 stays
open carrying this ADR as the recorded shape; its applications keep owner-provisioned privacy (a
member the owner has not provisioned still cannot have a drawer); and its owner's note stays the
measured record of why. The moment a second consumer meets the same dead end, this conversation
reopens with the same shape.

## Testing (acceptance criteria for the implementing change)

Host in-crate tests in `wasm_exec/data.rs` and over real HTTP with HS256 in `http_tests.rs`, plus
a black-box script over both consistency levels and `RESTACT_ISOLATION=process`:

1. **Admit and shape.** Governed + owner-frame admits; the stored record is marked, `$owner` is
   the switched principal, and `?meta=policy` on the new object reports `source: "self"`.
2. **Existence, both holes.** An object holding stored data and **no `$owner`** (first written by
   a bound `obj.set`) refuses `already exists` — the falsifying input for an `$owner`-keyed test.
   An interior path with no attrs and a populated descendant (`ws/A/notes` empty,
   `ws/A/notes/n1` holding data) refuses `has descendants`, **and afterwards**
   `nearest_marked_anchor("ws/A/notes/n1")` still resolves to the outer anchor.
3. **Ungoverned refuses** (`Ok(false)`), with and without `governed-creation` enabled — D-440
   stays closed through a verb.
4. **Foreign anchor refuses** with the existing manage message; **anchor `write` excluding the
   owner refuses** through rule 5.
5. **B0 matrix.** A subject the anchor admits for neither grant refuses; a subject admitted only
   by `write` gets a record granting write and **not** read (the drop-box shape); `public` in the
   anchor's `read` admits an arbitrary subject for read; `role:` in the anchor's list admits no
   subject; `S` = the owner and `subject = none` both yield the owner-only record.
6. **Bad subject** → `invalid-input` (empty; surrounding whitespace; a control character).
7. **The (c) pin.** The consumer's three probes (`setAt`/`setAtIf`/bound `set` of `$policy`)
   and the atomic-level `buffer_foreign_set` still refuse `'$policy' is a reserved system field`
   byte-identically at all four sites, after the change.
8. **Caller-independence.** An alice-triggered and a bob-triggered call produce identical records
   (`$owner: alice`); the real caller's roles are not consulted (a caller carrying a role the
   anchor names still receives the same record as one without it).
9. **Purity and level.** A `function` verb → `forbidden-side-effect`; inside an
   `atomic-invocation` frame → `unsupported-consistency`, nothing written, and the token absent
   from discovery at that level.
10. **Discovery and gates.** Token present iff inheritance on and level not atomic; a wasm
    component importing the function on a token-less host → `disallowed-import` at upload; the
    JS global on a token-less host → `unsupported-feature` before any store read; on a token-less
    host a positive control (the same script on a token-advertising host) succeeds, so the test
    is not satisfied by a function that always refuses.
11. **Isolation.** The full matrix under `RESTACT_ISOLATION=process` (the transcript's
    unmeasured cell).

No conformance case: exercising the binding requires deploying a verb, and the conformance suite
cannot assume a scripting tier (the ADR-0061/0071/0080 reasoning).

## Open questions for the upstream maintainer

1. **B0's evaluation form (D5)** — this ADR reads "the anchor names the subject" as "the anchor's
   stored list *admits* a subject-only principal for `S`" (so `public` admits; `role:` does not).
   The consumer's owner approved the wording, not this reading; if the literal string match is
   preferred, D5 shrinks to one sentence and the `public`-anchor cliff is accepted knowingly.
2. **`atomic-invocation` disposition (D6)** — refuse-and-withdraw (this draft, the `object-cas`
   precedent) vs. buffer-and-revalidate now.
3. **Token placement** — deferred to the implementing change: this record is docs-only, so the
   `object-create-private` registry row (A.4), the OpenAPI enum entry (A.6) and its two vendored
   copies land with the host PR rather than here, where a row for a function no host links would
   contradict the registry's own "in service" definition. When they land, this draft expects the
   Registered table as `provisional` (the ADR-0087/0092/0093/0094/0095 precedent); the maintainer
   may prefer the Reserved table until the host advertises it.
4. **The prefix-existence primitive** — a new store-trait method (this draft's recommendation) vs.
   a filtered `list_objects()` accepted as O(store) for v1.

## Amendments this ADR proposes to earlier records

Appended with this change as dated `## Amendment (2026-09-08)` sections, each **conditional on
this ADR's acceptance** and inert while it is `proposed`:

- **ADR-0062 R2** — *"verbs remain forbidden to write `$policy` at any tier"* becomes *"verbs
  cannot write `$policy` text at any tier; one host-templated creation function
  (`object.create-private`, ADR-0099) may create an object born with a host-authored record."*
- **ADR-0085 D3** — *"verbs stay policy-blind … no WIT, js-runner, or capability change"* gains
  the same carve-out, with the sentence that matters kept intact: a verb still can never create
  an object at an ungoverned path, because the function refuses before the self-anchoring branch.

## Appendix A — spec-text deltas for the implementing change (lift verbatim)

The implementing PR carries these alongside the code. Each is additive; no existing sentence is
removed or altered except where a list is extended.

**A.1 `spec/draft-byrd-restact-protocol-00.md` §Object Data Access** — a new bullet, placed after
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

**A.2 same draft, §Prefix-inherited object policy** — one clarifying sentence appended at the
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

**A.6 `openapi/x-restact-extension.schema.json`** — the `featureToken` enum gains one entry at
the end of the list (after `"llm-connector"`), then `make plugins-sync` refreshes the two vendored
copies under `plugins/`:

> `"object-create-private"`

**A.7 `wit/object.wit`** — the function and doc comment given in D1, inserted after `set-at-if`
and before `record object-shape`. `world.wit` is untouched.

## References

- The consumer's ask: `cognitivegears/tabularasa` `docs/notes/policy-from-verb-spec-ask-2026-09.md`
  (2026-09-08) — §2 the transcript and site table this ADR's baseline reproduces, §5 the four
  surfaces, §6.8 the three subject sources, §9 the ruling; its `docs/spec-changes.md` row of the
  same date; its `docs/plans/product-backlog-2026-09.md` Tier 3.1 and §6 decision 10; its
  `docs/benchmarks/appbench/runs/2026-09-03-lessons-learned.md` §2 item 2 (the Blocker).
- [ADR-0062](0062-prefix-inherited-object-policy.md) — anchors, the resolution ladder, rule 5,
  manage-tightening (Q3), **R2** (amended by this ADR);
  [ADR-0064](0064-manage-gated-anchor-policy-rewrite.md) — the anchor-self rewrite gate this
  function never reaches; [ADR-0085](0085-governed-creation-gate.md) — governed creation, **D3**
  (amended by this ADR), D1's parent/worker argument;
  [ADR-0031](0031-object-policy-inheritance-accessors.md) — the `$policy` record and its defaults;
  [ADR-0034](0034-object-ownership-transfer-and-raw-policy.md) — the `$owner` subject grammar D5
  mirrors; [ADR-0044](0044-runs-as-owner.md) — the switched frame (Decision, mechanics 2–3: the
  owning-subject-only principal that threads the subtree); [ADR-0084](0084-identity-invoker.md) —
  `identity.invoker()`, the guest-side attribution D8 relies on;
  [ADR-0061](0061-atomic-conditional-writes-and-cas.md), [ADR-0071](0071-verb-object-query.md),
  [ADR-0080](0080-verb-self-path.md) — the new-method-under-its-own-token precedents;
  [ADR-0046](0046-atomic-invocation-consistency.md)'s 2026-08-08 amendment — the refuse-and-withdraw
  disposition D6 copies; [ADR-0087](0087-secrets-backend-and-mediated-mount.md) D6/R4 and
  [ADR-0095](0095-typed-connectors-llm.md) D6 — the two host-authored birth-policy precedents;
  ADR-0095 D4 and D8 — the purity rule and the wasm-vs-scripting deploy-gate split D6/D7 follow;
  [ADR-0013](0013-consistency-and-transactions.md) / [ADR-0015](0015-conformance-minimal-core.md) —
  advertise-don't-mandate.
- Host sites at pin `76734ec5` (line numbers as cited, unchanged at `21c9d54`):
  `host/src/wasm_exec/data.rs` (`write_object_props_pre` :1013 and its lock :1045 / `was_created`
  :1050; `buffered_prop_write_check` :1546/:1555; `object_set_at` :1621/:1633; `object_set_at_if`
  :1669/:1682; `nearest_marked_anchor` :1763; `effective_object_policy` :1802/:1807-1815;
  `check_creation_gate` :1899/:1906-1908; `authorize_governed_policy_write` :1951;
  `authorize_marked_self_policy_rewrite` :1991; `check_object_write` :2094/:2151);
  `host/src/wasm_exec.rs` (`stamp_owner: false` :826; `buffer_foreign_set` :1132/:1145);
  `host/src/wasm_exec/props.rs:29`; `host/src/budget.rs:899`; `host/src/secrets.rs:605`;
  `host/src/policy.rs` (`Subject`, `parse`); `host/src/data_plane.rs:383`; `host/src/discovery.rs`
  (the conditional `governed-creation` push D7 mirrors).

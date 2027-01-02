---
slug: capability-confinement
name: 'Capability confinement: a verb never exceeds its caller'
sources:
  - path: host/src/wasm_exec/data.rs
  - path: host/src/wasm_exec/data/inherit_pass.rs
  - path: host/src/wasm_exec.rs
  - path: host/src/wasm_exec/types.rs
  - path: host/src/wasm_exec/anchor_delete.rs
  - path: host/src/wasm_exec/creation.rs
  - path: host/src/wasm_exec/governor_hold.rs
  - path: host/src/wasm_exec/props.rs
  - path: host/src/policy.rs
  - path: host/src/store.rs
  - path: host/src/store/record_scan.rs
  - path: host/src/canonical_json.rs
  - path: host/src/auth.rs
  - path: host/src/refused_subjects.rs
  - path: host/src/refused_subjects
  - path: spec/decisions/0225-an-operator-can-refuse-a-subject.md
  - path: wit/object.wit
  - path: spec/decisions/0003-untrusted-upload-trust-model.md
  - path: spec/decisions/0008-execution-identity-runs-as-caller.md
  - path: spec/decisions/0022-review-hardening-decisions.md
  - path: spec/decisions/0023-object-data-capability.md
  - path: spec/decisions/0044-runs-as-owner.md
  - path: spec/decisions/0196-lent-authority-runs-only-owner-written-code.md
  - path: spec/decisions/0197-lent-authority-reaches-only-owners-its-lender-chose.md
  - path: spec/decisions/0227-an-operator-decides-whose-code-runs-with-a-callers-authority.md
  - path: spec/decisions/0230-write-only-to-an-existing-object.md
  - path: spec/decisions/0046-atomic-invocation-consistency.md
  - path: scripts/spike-smoke.sh
  - path: scripts/auth-test.sh
  - path: host/src/identity.rs
  - path: host/src/write_scope.rs
  - path: spec/decisions/0173-pairwise-caller-identity.md
---

# Capability confinement: a verb never exceeds its caller

The host treats every upload as **untrusted and potentially malicious** (ADR-0003). By default,
a verb runs as its caller (ADR-0008). Its effective authority is the intersection of the caller's
authority, the verb's declared capabilities and the object or verb policy.

The exception is `?runs_as=owner` (ADR-0044). The host switches to the owner's subject-only
principal (`registrant_principal` in `host/src/wasm_exec.rs`) only after the real caller passes
the execute check.

A frame uses lent authority below a `runs_as=owner` switch or a hook's root, or during a
schedule or subscription firing. This narrows C1 for composed calls. For an uploaded verb that doesn't
switch authority itself, `DeployedVerb.code_writer` must show that its owner wrote the current
code with a full-authority credential (ADR-0196). The check runs in `invoke_core_resolved`
before the switch.

Before checking the writer, a lent frame checks the owner of a non-switching, non-native
callee. The owner must be the lender or the owner pinned for the exact call edge.
`CallerCtx.pinned_owner` comes from `DeploymentRecord.call_owners` recorded when the caller
was written, or from `RegistrationRecord.target_owner` at the root of a firing. This prevents
a `*:` pattern or a shadowing definition from running a stranger's code on lent authority
(ADR-0197).

`RESTACT_TRUSTED_AUTHORS` (ADR-0227) limits, for every frame, whose code may run with the principal's authority. After the two lent-authority checks and before the switch, `invoke_core_resolved` asks `trusted_author_admits` (`host/src/policy.rs`), which reads only the principal and the verb's `AuthorFacts` (owner, code writer, grants, `runs_as=owner`, native). A refusal is `403 forbidden` with one fixed detail; a hook's root is exempt. Unset, every verb is admitted. An isolation worker reads the same variable, and a value it cannot use trusts nobody (`trusted_authors_or_nobody`).

An operator can refuse a subject (`host/src/refused_subjects.rs`; ADR-0225). The list is asked wherever a subject
signs in or something starts as one: every credential (`SubjectRules::classify`, and the delegated token's subject and
actor in `edge_auth.rs`), a grant's exchange and redemption, the liveness of a grant a firing runs under, a schedule or
subscription firing, a lifecycle hook, the `runs_as=owner` switch (natives included, `503 unavailable`, after the
execute, lent-authority and trusted-author checks) and an open event stream. One call tree decides from the list it
began with (`hold` / `of_tree`), a sign-in from the list as it is now (`current`). Nothing stored changes, and the
rule that binds a token to one actor still counts a refused grant as live.

**C1 — the `object` capability never exceeds the caller.** The bound `get`/`set`/`remove` and
`get-at`/`remove-at` resolve through `ExecCtx::bound_read_allowed` (the object's gate, asked before `get` searches for an inherited value), `buffered_prop_read_checked` / `buffered_prop_write_check` / `object_get_at_checked` in
`host/src/wasm_exec/data.rs`. They apply the SAME whole-object `$policy` gate
(`object_read_allowed_checked` in `host/src/wasm_exec/data.rs`, `object_policy_from_attrs` in `host/src/store.rs`) and resolve each
property's ACL registry-wide against the object's `$owner` — identical to the data plane's
`read_object_checked` / `write_object_props_as`.
An object with no `$policy` is its owner's alone, and public-read when `anonymous` owns it or nobody does (ADR-0226).
On a server with authentication, startup seeding marks what it writes (`$seeded`, host-owned). `closed_by_seeding` in `host/src/policy.rs` then keeps `owner` from naming a caller without a subject in a write or delete decision, which `allows_write_ctx`, `allows_delete_ctx` and `owns` ask of the record that decides; only `Principal::seeder` is exempt.
`walk_above` in `data.rs` is the one walk for what the ancestors give such an object: a marked anchor anywhere
above, else the `read` list that the nearest ancestor with a `$policy` hands down with `inherit: ["read"]`. The read
gate and the replay floor share it, `inherited` in a `read` list stands for what it finds (`lists_above`; it admits a
reader, never the use of a connector or secret, `read_object_for_use`), and `wasm_exec/anchor_delete.rs` refuses a delete that would give a stored object
below new readers. The walk reads of each ancestor only what it judges by (`Store::get_rule`: the `$policy`, the `$owner`
and the properties that policy names), so its cost seldom depends on what else the ancestor holds: PostgreSQL loads a
record whole when its rule has a `prop:` matcher, and `FsStore` when it does not hold the rule. Outside a listing, whose
rows share what was read, it reads the rule anew for every object it judges, so a changed rule decides the next read. A rule that begins to use another member of the
record adds it to `rule_of` in `host/src/store.rs`. The write-authorization core is factored once:
`check_object_write` / `check_object_size` (data.rs), shared verbatim by the data plane, the
buffered capability checks, and the ADR-0046 atomic commit (`persist_atomic` in wasm_exec.rs).
The rules of a write that creates an object are one ordered list (`wasm_exec/creation.rs`): where nothing is
stored, the write calls ask it for both the caller's authority and the admission rules (the bound object's buffered
write and the checks repeated at commit call the same rules one by one), and the answer for an object the caller may not read walks the whole list over an empty path.
Below a marked anchor, `ExecCtx::creation_gate_anchor` asks the anchor's `create` list where it has one and nothing is stored, and its `write` list otherwise; the server's own writes (seeds, host rows) ask `write`. `EffectivePolicy` answers two write questions: `allows_data_write` counts `creator` (the object's own signed-in `$owner`), and `allows_verb_write`, which defining, replacing or removing a verb and a cascading delete ask, does not.
`HostState::get_at_bound` answers a `get-at` of the bound object's own path (a literal comparison, as `set-at` makes) from the invocation's buffer for the names it wrote or removed, through the bound `get`'s read gate, and from a fresh store read for every other name (ADR-0080).
`get-many-at` (`HostState::get_many_at_values`) gives for each name what `get-at` would, under the same read gates and the same view of the call's own writes, and takes the object's own values from one version of it (ADR-0237).

`delete` and `delete-at` are not property helpers: both run the data plane's checks (`ExecCtx::delete_checks_locked`, whose `delete_authority` decides `$policy.delete` and the governing anchor) and its removal (`object_delete_checked`). `delete-at` runs them at the call, through `object_delete_as`. A bound `delete` is checked against the snapshot at the call. At commit, under one lock set, its checks run first, then `judge_at_commit` checks each buffered name against its declared `final` and `acl` (a refusal ends the call and nothing is stored), then the object is removed and the frame's `shared` writes are stored. A bound `delete` closes only the deleted path, so the verb's `shared` members stay writable. Where a frame's writes commit together (the `atomic-invocation` level, and every HTTP frame) both buffer instead (`ObjData.deleted`, `ForeignBuf.deleted`, counted against `MAX_FOREIGN_PATHS`): `persist_atomic` re-runs the delete's checks under the sorted lock set (`delete_checks_locked`, with the other deleted paths as `departing`, so an anchor can go with the objects below it), then records each `onDelete` boundary and tombstone (`delete_prepare_locked`), and commits the deletions with the puts in one `Store::put_delete_batch`; the hooks fire after the locks are released.
The data plane's cascading delete (strict binding) needs, for each anchored definition, the authority of a direct verb delete, and refuses `object-binding`, removing nothing, while one runs as its owner or has the invoker grant (ADR-0217). A request that carries `_cascade=refuse` is refused at the same point while any verb would be removed (ADR-0219). The same delete is refused while an object is stored below the path and a verb it would remove declares a closed data property (`shared`, or a `read` list without `public`; ADR-0222). A `props` write or `code` delete that would drop such a declaration is refused `conflict` while objects it may cover are stored.
An `instance` name is not held where another verb that stays declares it with the same readers for every object the rule covers (`ExecCtx::names_held`).
A caller who may remove a verb that a write gate would not let change it may still open its closed rules, with `If-Match` on the stored declarations (`opening_write` in `host/src/management.rs`).
Under strict binding the delete removes the object's row and the `@shared` rows at its path and at the patterns anchored there, whether or not their verbs remain and less those a native verb declares (`ExecCtx::cleared_shared_keys`; a failed listing is a `503`, or a `504` past the deadline, before anything changes), in one `Store::put_delete_batch`, holding the object's lock and the one lock of the shared state anchored there (`registry::shared_lock_key`), which every shared write takes, and then the verbs, so a store fault between the two leaves verbs at a path with no object and no shared value of theirs; where the `Fs` batch removes shared state it flushes `state/` before it unlinks the object's row, and a rollback that cannot restore the row restores none of its shared state. The `onDelete` hook fires for the removed row all the same (`object_delete_then_hook`). A repeated `DELETE` there removes them and clears the same `@shared` rows, needs only `manage` on each (ADR-0030, ADR-0217 D7), and is otherwise `not-found` (`absent_delete_checks`).
`remove-bytes` and `remove-bytes-at` take the binary reference off an object as a binary write would put it on: the same `blob_write_gate` through `ExecCtx::remove_blob_gate`, which answers a caller who may not read the object as an absent one (`not-found`). A removal of the bound object, or of a foreign one at the atomic level, is a tombstone of the three `$blob*` members that commits with the frame's writes; at the default level `ExecCtx::object_remove_blob` removes it at the call under the object's lock and fires `onChange`. A removal where no `$blob` is in view writes and publishes nothing.
An inherited value follows the call's own writes: a write to another object drops every remembered value, the bound `get` and `get-at` walk the holders with the call's buffered writes in place of the stored records, under the same holder checks, and a successful `set-at-if` or `update-at-if` of the bound object's path replaces the loaded value and any buffered write of that name (a `remove-at-if` that removes something drops both); the first such swap on an object loaded as absent also loads the stored row, owner included, and ends the pending create (ADR-0080). A `delete-at` drops every remembered value too, and a held `delete` of the bound object is skipped by that walk, so no `get` or `get-at` of the frame takes a value from a holder the call deleted (ADR-0080, ADR-0208).
The values an object inherits are resolved by one pass over its ancestors (`ExecCtx::inherit_pass` in `host/src/wasm_exec/data/inherit_pass.rs`), which applies the holder checks and counts only what the caller may read toward the bound on one read's answer (ADR-0112). An ancestor that may hold a value still looked for is read whole, one at a time; once none is looked for, the read of one object asks for the rules of the ancestors above the nearest together (`Store::get_rules`). The rows of a listing ask for each on its own. It also reports the nearest value or default it passed over because the caller may not read it, which only the host's own reads of a connector or a budget use. A bound verb is not refused for it: past the bound its snapshot seeds none and each `get` resolves its own value, and a frame keeps at most the bound of them (`keep_inherited`). A frame on lent authority (ADR-0196) seeds and keeps none: each `get` resolves the value again. A secret is no object, so nothing is inherited by one and no pass runs for it (ADR-0087).
A change to authorization belongs in that shared core, never in one caller of it.
One answer comes from the store: whether a value that a listing leaves out names the caller, which a `prop:` matcher asks (ADR-0042). The rule is `named_subjects` in `host/src/policy.rs`, and `NamesSubject` in `host/src/store.rs`, `Scan::names` in `host/src/store/record_scan.rs` and `LOAD_ONLY_SQL` in `host/src/pg/store.rs` apply it to the stored value; the four change together.
The write core also judges every incoming `$policy` by the data plane's rule before it reads the store, and stores it canonical (`canonical_policy_text` in `host/src/write_rules.rs`, ADR-0031). Under the object's lock, after the checks of authority and preconditions, it judges the policy once more against the owner of the row it is about to store: from anybody else the policy names all three lists (`unnamed_lists_refusal`). A host row is exempt.
A locked write body can mark its refusal (`MetHidden`), and `ExecCtx::with_hidden_answer` (`wasm_exec/governor_hold.rs`) then makes it once the locks are released. A commit does the same through `refused_unseen` and `unseen_answer` in `host/src/wasm_exec.rs`.
Two rules are deliberately applied at every call site instead. The first is the invocation write scope (ADR-0187). It is not authorization of the caller, it is a deny-only bound the caller sets on one request, and it must also cover writes the shared core never sees (`event.publish`, the `runs_as` switch, a typed connector call). `write_scope_refusal`, beside `write_stateless_refusal` in `data.rs`, is the single predicate for a write by path: every write import and `publish` ask it. The `runs_as` switch in `invoke_core` and the connector call ask `TreeWriteScope::admits_owner` instead, since they decide on the owner of the verb or connector, not a path. The commit re-asks `write_scope_refusal` for each written object as a backstop. A new write function added without the call is unscoped, so the per-function cells in `scripts/verb-contract-test.sh` are its guard. The second is the connector prefix (ADR-0094): no verb creates, changes or deletes an object under it, whoever it runs as. `ExecCtx::connector_write_check` decides from the path, each object write call asks it through `HostState::target_refusal` or `bound_target_refusal`, and the commit asks again; events and `shared` members are not judged by it, and `connector_write_tests.rs` is its guard.
Property values are typed JSON (ADR-0136): every writer (data plane, verb `set`/`set-at`/`set-at-if`/`update-at`/`update-at-if`, native `set_value`, lifecycle) passes `canonical_json::normalize_value` in `host/src/canonical_json.rs`, the single admission point for the I-JSON number rule and the `MAX_VALUE_DEPTH` bound (64 levels, a constant, not an environment variable); typed values grant no authority.

`update-at` and `update-at-if` (ADR-0230) are the same cross-object writes with an existence test added, never a creation. A held `update-at` marks its path, and the commit tests the mark under the write lock before every other gate: a row that is gone fails the whole write set with `conflict`.
`remove-at-if` (ADR-0127 D9) is the same compare-and-swap with a removal in place of the write, under the authority of `remove-at`.

**C2 — function purity.** Each frame carries its verb kind; a `function` may not mutate observable
state: `object.set`/`set-at`/`update-at`/`update-at-if`/`remove`/`remove-at`/`remove-at-if`/`delete`/`delete-at`/`remove-bytes`/`remove-bytes-at` and `event.publish`/`publish-ephemeral` refuse with `403 forbidden-side-effect`, and
`compose.invoke` refuses a function→action edge, judged by the kind recorded for the edge when the caller was written
(`DeploymentRecord.action_calls`, ADR-0043). Deploy-time, `validate_function_call_edges`
(`wasm_exec/deploy.rs`) rejects a function whose declared call list names a deployed action, and
`call_allowed` (`wasm_exec/types.rs`) evaluates declared calls including `*:<verb>` patterns
(ADR-0043; actions only).

The subject matcher vocabulary
(`public`/`owner`/`sub:`/`role:`/`group:`/`scope:`/`claim:`, plus the instance-only `prop:<name>`)
lives in `host/src/policy.rs`. Verb policies, property ACLs and `$policy` draw from this
vocabulary. Only the `read` list of an object's `$policy` accepts `inherited`, and only `write` and `delete` of a `$policy`
with `inherit: true` accept `creator`. Verb policies also accept `readers:<path>`. This makes three decisions possible (`policy::Decision`). The check
can admit the caller, refuse the caller or fail to decide because a store read failed. A
failed read never grants access. If no other matcher admits the caller, the host returns `503`.
The black-box checks run in `scripts/spike-smoke.sh` and `scripts/auth-test.sh`.

**A verb changes no member list (ADR-0042).** A `prop:` property may hold a list of names. Where the object's own
`$policy` names it, `host/src/wasm_exec/member_list.rs` refuses every verb-tier write or removal, at the call and again
under the object's lock at commit; the data plane, seeds and the host's own rows do not meet the check.

**The publish list (ADR-0223).** The `event` grant does not say on which topics a verb may publish. The `publish`
list of the `$policy` that governs the topic's object does, and `RESTACT_EVENT_PUBLISH_DEFAULT` where it has none.
Beside the subject matchers, its `code:` entries judge who wrote the running code, the fact lent authority records.
`publish` and `publish-ephemeral` run the same checks in the same order (`HostState::publish_event`, ADR-0233).
`PublishList` in `host/src/policy.rs` is the one validator for the stored list and the default.

**Identity is per frame and pairwise by default (ADR-0173).** The ambient `identity` interface answers from the
frame's runs-as subject and the verb OWNER: `identity::Host` (in `host/src/wasm_exec.rs`; `host/src/identity.rs` holds the derivation, key id and settings) returns an HMAC-SHA-256 name, the
same for every verb of one owner, unless the operator discloses (`RESTACT_IDENTITY_DISCLOSE_REAL`, feature
`identity-real`). `actor()` needs no key and reads the fixed string `delegated`. `claim()` is withheld except operator-listed names; roles, scopes and groups stay real. The
authorization matchers above still compare the real subject, and `set-subject`/`set-subject-at` (feature
`object-set-subject`, `object` capability) are how a verb stores the real subject for `prop:` matchers. On a pairwise host they are refused unless the caller's credential carries the `identity:disclose` scope and the frame has no delegation actor; a frame on a chain rooted in its verb's owner (`runs_as=owner`, hooks, a registrant's own verb, and the owner's own verbs composed below those) is exempt, delegated or not, while a third party's verb composing the owner's verb is not. No refusal text
built in the engine names a principal. The llm budget keys its per-caller entries by the same rule, through
`IdentityConfig::visible_subject` for the budget's owner (ADR-0174).

**The API root's path is a constant (ADR-0204 D4).** `host.api-root` (feature `host-api-root`) answers `/act` from the
`host::Host` implementation in `host/src/wasm_exec.rs`, for every verb in every frame. It reads neither the request nor
a setting, so both executor backends give the same answer and a worker is handed nothing for it.

---
status: accepted
amends: [27, 52, 84, 109, 125]
summary: >-
  A verb reads a pairwise subject by default: HMAC-SHA-256 under a server-held key over the frame's verb
  owner and runs-as subject. claim() returns only operator-listed names. RESTACT_IDENTITY_DISCLOSE_REAL
  restores real identities. Native verbs read the same values; real_* accessors give server code the real one.
---
# ADR-0173 — Pairwise caller identity by default (restactd#1495)

**Status.** Proposed 2026-11-15; accepted 2026-11-16 (approved by Nathan Byrd with the plan, including D3's key id). **Amends:** ADR-0027 (Sub-decision 1 is superseded in its disclosure stance;
the interface stays ambient), ADR-0084 (the value form of `invoker()`), ADR-0109 D11 (the value form of `actor()`, the fixed string `delegated`,
and its native-verb parity sentence, which D9 now restores), ADR-0052 §2 (the `NativeCtx` identity accessors), ADR-0125 D3 (one more store artifact, one more entry a data directory may hold).
**Feature tokens:** `identity-subject-kind` (always advertised with `caller-identity`), `identity-real` (advertised
only when the operator discloses), `object-set-subject` (always advertised). **Driven by:** restactd#1495, which
implements restact/restact#150 (merged as restact/restact#152) and restact/restact#155 (merged as
restact/restact#156). **Relates to:** [restact#151](https://github.com/restact/restact/issues/151), decided by
[restact#162](https://github.com/restact/restact/pull/162) (hook input and event payloads carry real subjects, D11), restact/restact-js#100 (the JavaScript host re-pins the runner that bridges `subject-kind`).

**Amended** on 2026-11-18: native verbs read pairwise values by default and the real identity only through
`real_*` accessors, so a native verb's output no longer carries the real subject to a verb that composes it (D9
replaced; Alternatives, Consequences, Channel reach and Residual risk follow). Ruled by Christopher Byrd,
2026-11-17. This also amends ADR-0052 §2.

**Amended** on 2026-11-17: `actor()` reads the fixed string `delegated` when the host does not disclose, never a pairwise form,
and needs no key (so it no longer traps); the Delegation draft's value-form rule is the source (approved by Christopher Byrd,
2026-11-17). D4's table and its trappable sentence, the Context list and D8 say so below. D10's engine messages read `may not …`
(the wording of the refusal scrub merged beside this change), not `the caller may not …`.

**Amended** on 2026-11-17: the store records the identity mode (`pairwise` or `real`) beside the key id, a boot over data
whose recorded mode differs from `RESTACT_IDENTITY_DISCLOSE_REAL` refuses, and `restactd identity-key mode <pairwise|real>`
switches it offline (approved by Christopher Byrd, 2026-11-17). D3 and the last residual-risk bullet say so below.

**Amendments, approved by Nathan Byrd on 2026-11-16:** D3 (`--replace` and the reset), D7, D11 and Consequences were
edited in place after the whole-branch reviews.

**Amendment, approved by Chris Byrd on 2026-12-24:** D7.

**Standard changes, approved by Nathan Byrd on 2026-11-15:** additive `wit/` (a `subject-form` enum and a
`subject-kind` function on `identity`, `set-subject` and `set-subject-at` on `object`) and three `featureToken` enum
values in the x-restact schema. The draft text is already merged in restact/restact at a0822e8. The edits to the doc
comments of existing `identity` declarations (`subject`, `claim`, `invoker`, `actor`) and to the interface's header
comment are not declaration changes, but they still need a maintainer's approval (ADR-0116).

## Context

restactd links the `identity` interface into every verb that imports it and gives the verb the real subject, every
role, scope and group, and every scalar claim of the bearer token (`identity::Host` in `host/src/wasm_exec.rs`;
ADR-0027 Sub-decision 1). The scalar claims include `sub`, `email`, `iat`, `exp` and, on a delegated token, `grant`
(`scalar_claims_from_value`, `host/src/auth.rs:466`, skips only `act`). ADR-0027 reasoned that identity grants no
authority. That is true, but a subject or an email address is personal data, and the author of a verb is not a party
the caller chose to give it to. restactd is the reference host and people deploy it as is, so its default should
protect the caller.

The merged draft (§"Caller Identity" of draft-byrd-restact-protocol-00) now requires that a server give a verb a
**pairwise subject** unless its operator has configured it to disclose the real identity:

- an opaque identifier for one subject towards one verb owner, computed with a keyed PRF under a key only the server
  holds, the same on every request, node and restart, different between owners, and the same for every verb of one
  owner;
- `claim()` returns none except names the operator lists, and the list never holds `sub`;
- `invoker()` returns the pairwise form too, and `actor()` returns the fixed string `delegated`;
- `subject-kind()` tells the verb which form it has; `identity-real` advertises the disclosing setting;
- a server that advertises `prop-matchers` and gives pairwise subjects and the `object` capability offers
  `set-subject`/`set-subject-at`, because a verb can no longer name its caller for a `prop:` matcher by writing
  `subject()`.

## Decisions

### D1. Pairwise by default; one operator setting discloses the real identity

`RESTACT_IDENTITY_DISCLOSE_REAL` (boolean, default off; a value that is not a boolean refuses boot, like
`RESTACT_ALLOW_UNAUTHENTICATED_BIND`). Off: every subject the `identity` interface returns is pairwise and
`subject-kind()` returns `pairwise`. On: the interface behaves as before this ADR and `subject-kind()` returns `real`.
Discovery advertises `identity-subject-kind` unconditionally (wherever `caller-identity` is, which is always), and
`identity-real` exactly when the setting is on. The setting is the server's as a whole; there is no per-verb or
per-owner override.

`identity` stays **ambient**: no deploy grant, no `CapSet` bit. What changes is what it returns. This supersedes ADR-0027
Sub-decision 1's premise that "learning the caller's own identity is not an escalation" for the identifier and claims;
its reasoning stands for roles, scopes and groups (D5).

A verb that requires `identity-real` (`?requires=identity-real`) is refused at deploy with `501 unsupported-feature` on
a host that does not disclose (the existing check, `host/src/management.rs:338`), and refused at invocation the same way
if the host later stops disclosing (`ExecCtx::unadvertised_required`).

### D2. Derivation, and the key id

`pairwise(owner, subject) = base64url_nopad(HMAC-SHA-256(K, m))` where `m` is, in order:

1. one octet: `0x00` if the owner is the anonymous identity (the stored owner string `anonymous`, ADR-0017), else `0x01`;
2. the owner subject's length in octets, as four octets, most significant first (zero for the anonymous identity);
3. the owner subject in UTF-8 (nothing for the anonymous identity);
4. the subject in UTF-8.

The output is 32 octets, 43 characters in `[A-Za-z0-9_-]`, a valid object-name segment. The host uses the crates it
already has (`hmac` 0.13 with `sha2` 0.11, and `base64` 0.23's `URL_SAFE_NO_PAD`, as `host/src/auth.rs` does). No
caching: one HMAC per call.

The **key id** is `HMAC-SHA-256(K, 0x02 ‖ "restact identity key id")`, 32 octets. Its first octet cannot begin a
pairwise message (those begin `0x00` or `0x01`), and a PRF output reveals nothing of `K`, so it is not a secret (D3).

**Test vectors** (`K` = the 32 octets `00 01 02 … 1f`). The same rows ship as a machine-readable fixture,
`host/tests/fixtures/pairwise-subject-vectors.json`, which the host's unit test reads and restact-js copies:

| owner | subject | `m` (hex) | pairwise |
|---|---|---|---|
| `alice` | `bob@example.com` | `0100000005616c696365626f62406578616d706c652e636f6d` | `UWQnw3Z5sWC6F5Nr5Ht3WzTst1AndbzP9RWkG56E-Bs` |
| anonymous identity | `bob@example.com` | `0000000000626f62406578616d706c652e636f6d` | `ntlc-cHPrJ85kOESNUaA_v5L62pgP7Ai0000h2Vy3N4` |
| `carol` | `bob@example.com` | `01000000056361726f6c626f62406578616d706c652e636f6d` | `-jnLxcgwxjmYmkKOVTQIJg0hrIibVXSEaoh3ybWabT0` |
| `alice` | `alice` | `0100000005616c696365616c696365` | `1J8viswsNSSCYUrSU14W6OvcC4JB5jimYl6Eg-QqT90` |
| `ali` | `cebob@example.com` | `0100000003616c696365626f62406578616d706c652e636f6d` | `4oDfyYVH3apf96juaN4I3Rsjntwc9ClLprFu-kC-iAE` |
| `Zoë` | `bob` | `01000000045a6fc3ab626f62` | `ULYlOgQzBwaM7-xmlCRZKtPlyhmCw55UmndCqfFK4e4` |
| `a` × 300 | `bob` | `010000012c` ‖ `61` × 300 ‖ `626f62` | `2ZxDdykhVDxXaLRz0HZHM5WoT1ERMjZ2cRAsSd2iLYU` |
| `alice` | U+1F600 | `0100000005616c696365f09f9880` | `RIw6yGlEwtDhbeSM3jAd-UeDM9k4c9sW9n6OBZa7qRk` |
| U+1F600 | `José` | `0100000004f09f98804a6f73c3a9` | `XP3rmhK8igJmgwddJODLfAAILC_75c7cjYDruXDlA7s` |

Key id under the same `K`: `OZCqPrKz6v-5J48KclUJwsi9UdfweKW3Vb0cTcuSINc` (base64url of
`3990aa3e…cb9220d7`).

Rows 1 and 5 share the concatenation `alicebob@example.com`; the length prefix separates them. Row 6 pins that the
length counts UTF-8 octets; row 7 exercises the second length octet; rows 8 and 9 put a four-octet UTF-8 character in
each position. Rows 1, 2, 7, 9 and the key id were cross-checked with `openssl dgst -sha256 -mac HMAC`.

### D3. The identity key and the key id

One 32-octet key per store, the same for every node and worker over that store, and beside the data a non-secret key
id (D2) recording which key the data was written under.

| Store | Key | Key id |
|---|---|---|
| Mem | a `Mutex<Option<[u8; 32]>>` on the `MemStore` | the same shape |
| Fs | `<RESTACT_DATA_DIR>/identity.key`, beside `store/` (only the parent reads it, and a worker is granted `store/`, never the key; D8), through `keyfile.rs` as `page-token.key` is (0600 `create_new` temp file hard-linked into place; read `O_NOFOLLOW` and checked: regular file, the server's user, no group or other bits, exactly 32 octets). A replacement renames a checked temp file over it. | `<RESTACT_DATA_DIR>/store/identity.key-id`, written with `write_atomic`, an optional member of `STORE_ARTIFACTS` |
| PostgreSQL | the `host_keys` row `identity` (table and its 32-octet `CHECK` exist since migration 0007; no migration) | the `host_keys` row `identity-id` |

`Store` gains four methods with no default bodies (so every store, test wrappers included, forwards them):
`load_identity_key()`, `put_identity_key(key, replace)` (insert-if-absent, or upsert when `replace`; returns the stored
key), `identity_key_id()`, `put_identity_key_id(id)`. And one with a default body, `holds_data()`: any deployment, or
any object (`query` with prefix `""` and limit 1). Objects (including `@shared/<def>` rows) and deployments are where
verb data keyed by pairwise subjects can live; registrations, grants and blobs alone cannot hold it.

**The recorded mode.** The store also holds the mode the data was written under, `pairwise` or `real`: Fs
`<RESTACT_DATA_DIR>/store/identity.mode` (the word and an optional newline, an optional member of `STORE_ARTIFACTS`),
PostgreSQL a one-row table `identity_mode` (migration 0022), Mem a field. A record that is not one of the two words
refuses boot, with data or without. After the boot is accepted the host records the configured mode: it replaces a
differing record, and where there is none it claims the record insert-if-absent and refuses if another node
recorded the other mode first.

**Boot resolution** (`serve()`, right after the page-token key at `host/src/server/serve.rs:270`, before the executor
is built and before any bootstrap writes). `holds_data()` is read **first**: a node of this build always stores the key
before it writes data, so a store with data has a key, and two PostgreSQL nodes booting together over an empty database
cannot see each other's bootstrap rows without also seeing the key. The mode rows come before the key rows.

| Store | Recorded mode | Boot |
|---|---|---|
| data | differs from the configured mode | refuse: this data was written under the other mode |
| data | matches | continue to the key rows |
| data | none recorded | continue to the key rows; claim the record as for no data |
| no data | none recorded | continue to the key rows; claim the record insert-if-absent, refuse if another node recorded the other mode first |
| no data | recorded | continue to the key rows; a record that differs is replaced with the configured mode |

| Store | Key | Key id | Boot |
|---|---|---|---|
| no data | any | any | insert-if-absent a fresh key (32 octets from `getrandom`), read it back, write its id; run. Disclosing or not. |
| data | present | matches | run |
| data | present | absent | write the id; run (a store from before key ids, or one restored from a pre-feature snapshot) |
| data | present | differs | refuse: this data was written under another key |
| data | absent | present | refuse (disclosing: run keyless, with a warning): the key is lost |
| data | absent | absent | refuse (disclosing: run keyless): this store never had a key |

A restore of a snapshot taken before the store had a key id, beside a live key, lands in the key-present, key-id-absent row:
the next boot adopts the data under that key. That is acceptable because only data from before pairwise identity can lack
an id in a snapshot `checkpoint` wrote, and such data holds no identifier the key could contradict. A hand copy that
leaves `store/identity.key-id` out lands in the same row, which is why the storage guide says to keep it.

A key file that fails a check refuses boot in every row, disclosing or not, as a bad `page-token.key` does. Each refusal
is `fatal:` on the boot target with `BootError::refused`, and names its case and its remedy:

- *never had a key:* "identity key: this store holds data but has never had an identity key (it was written by a build
  before pairwise identity). Stop the server and run `restactd identity-key create`, or set
  RESTACT_IDENTITY_DISCLOSE_REAL=1 to keep giving verbs the real identity."
- *lost:* "identity key: this store's data was written under an identity key that is missing. Put it back from a backup
  (`<data-dir>/identity.key`, or the `host_keys` row `identity`). `restactd identity-key create --replace` makes a new
  key instead, which changes every identifier verbs have stored."
- *differs:* "identity key: this store's data was written under a different identity key than the one present. Put the
  matching key in place. `restactd identity-key create --replace` adopts a new key instead, which changes every
  identifier verbs have stored."
- *mode mismatch:* "identity mode: this store's data was written under the `<was>` identity mode, but
  RESTACT_IDENTITY_DISCLOSE_REAL asks for `<want>`. Set RESTACT_IDENTITY_DISCLOSE_REAL to match (on is real, off is
  pairwise), or stop the server and run `restactd identity-key mode <want>`, which changes every identifier verbs read."

The boot is quiet by default (`host/src/server/serve.rs:249-250`): one line only when the host discloses, runs keyless,
or has just created a key.

**The operator act** is a one-shot command, `restactd identity-key create [--replace]`, with a sibling,
`restactd identity-key mode <pairwise|real>`, that records the mode offline under the same lock (or the same PostgreSQL
connection) and never prints the key. `mode` exits `0` switched (stderr says every identifier verbs read has changed),
`3` already in that mode, `1` pairwise with no key (run `create` first), `2` usage or an in-memory host, `6` busy; it
needs a complete store root and creates no layout. A record that fails to parse (a damaged `store/identity.mode`) refuses
boot naming the command, and `mode` overwrites it; one that cannot be read at all exits `1` and is left as found. On
PostgreSQL it needs the `identity_mode` table and says to start a node once when the database lacks it.

`create` on the filesystem takes the data
directory lock offline (ADR-0125 D1). PostgreSQL: it connects as `restactd audit` does and migrates nothing; the docs
say to stop every node first. It never prints the key. Exit codes: `0` created (or replaced); `3` a key is already
present, nothing changed (so a Kubernetes Job or a Helm hook can run it on every deploy); `1` refused: a key id is
recorded but no key, so a key existed and was lost (the text says to restore it, or pass `--replace`); `2` usage or an
in-memory host; `6` busy (a server holds the data directory). `--replace` writes a new key and its id over a readable
key, or over none, and says that every identifier changes. It does not repair a malformed key file (wrong length, mode
or type): the existing key is read first, so that is refused with exit `1`, and the operator fixes it (`chmod`) or
removes it first.

**Lifecycle.** `wipe_all` (the admin reset, `POST /admin/reset`) keeps the key, its id (`store/identity.key-id`) and the
recorded mode (`store/identity.mode`) on every store, as it keeps the page-token key. A checkpoint carries the
key id and `store/identity.mode` but not the key. `restactd restore` installs the snapshot's key id and mode with the other
artifacts (a snapshot without a mode leaves the target's unrecorded, and the next boot writes it), leaves the live key
in place, and accepts a data directory that holds only `identity.key` (one more entry in ADR-0125 D3 step 2's list), so
an operator can place a deployment's key before restoring its snapshot elsewhere. A restore that pairs data with the
wrong key, or with none, therefore refuses at the next boot with the case named. On PostgreSQL the key and its id both
live in `host_keys` and the mode in `identity_mode`; `pg_dump` carries them and the reset keeps them.

The key and its id are outside the object namespace: no data-plane path, listing, query, discovery field, OpenAPI
document or log line reaches either.

### D4. What each frame reads

Each frame's values are computed from two inputs the frame already has: the frame's **runs-as principal**
(`HostState.principal`, already switched by `invoke_core_resolved` for `runs_as=owner`, and the registrant principal in
hook, schedule and subscription trees), and the **owner of the verb that runs in the frame** (`dv.policy.owner`, a new
`HostState.owner` field set wherever `HostState` is built). The originator (`HostState.invoker`) and the actor
(`HostState.actor`) are threaded as today. The executor receives the key, the setting and the claim list as one
`IdentityConfig` argument of its constructors (beside the page-token key), so no executor exists without one.

| Frame | runs-as principal | owner | `subject()` | `invoker()` (granted) | `actor()` |
|---|---|---|---|---|---|
| Root, runs as caller | caller | verb's owner | pw(owner, caller) | pw(owner, caller) | `delegated` |
| Composed child, other owner | caller | child's owner | pw(child owner, caller) | pw(child owner, originator) | `delegated` |
| `runs_as=owner` | owner O | O | pw(O, O) | pw(O, originator) | `delegated` |
| Lifecycle hook | hook owner H (registrant) | H | pw(H, H) | pw(H, H) | `delegated` |
| Schedule / subscription | registrant R | verb owner V | pw(V, R) | pw(V, R) | `delegated` |
| Accessor dispatch | caller | accessor's owner | as a root | as a root | as a root |
| Anonymous principal | — | — | none | none (anonymous originator) | none |

`is-anonymous()` is unchanged. `subject-kind()` depends only on D1's setting, never on the caller. `invoker() !=
subject()` still detects a switched frame (ADR-0084 rule 2): both are computed over the same owner.

`identity.subject` and `identity.invoker` become `trappable` in the host's `bindgen!` import list
(`host/src/wasm_exec.rs:126`): with no key and no disclosure (reachable only through a fault, after D3) they trap with
an `internal` host error rather than return a real value or a misleading none. `identity.actor` is not trappable: it
returns `delegated` without a key, and the actor's real id only on a disclosing host.

### D5. Claims, roles, scopes, groups

`claim(name)` returns none unless the host discloses, except for a name on `RESTACT_IDENTITY_CLAIMS` (a comma-separated
list of claim names, default empty). The list is refused at boot if it names `sub`, `act`, `grant` (a delegated
token's grant id is per user, so it would link a caller across owners) or the configured `RESTACT_OIDC_SUBJECT_CLAIM`,
or holds an empty or malformed entry. When disclosing, `claim()` returns every claim as before.

Roles, scopes and groups are returned as today. Per-name withholding lists (the draft's MAY) are **not** in this change;
they are a follow-up issue. Until then an operator whose group names are sensitive cannot hide them from verbs.

### D6. `subject-kind` in WIT, and the enum's name

The draft names the function `subject-kind` and does not name the type. The type cannot also be `subject-kind`: WIT
requires every name in an interface to be strongly unique across types and functions (`wit-parser` 0.261.0,
`ast/resolve.rs` `resolve_interface`, "All names in an interface must be strongly unique"; `wasm-tools` 1.262.0
answers `duplicate name 'subject-kind'`). The type is `subject-form`, the registry's own word ("the form of every
subject the interface returns"):

```wit
enum subject-form { real, pairwise }
subject-kind: func() -> subject-form;
```

Both are appended to `interface identity` (additive: already-compiled components keep linking). Script tiers return the
case name as a string: `caller.subjectKind()` in JavaScript and `caller.subject_kind()` in Python, `"real"` or
`"pairwise"`. The Rust SDK re-exports the enum as `restact_sdk::caller::SubjectForm`.

### D7. `set-subject` and `set-subject-at`

Appended to `interface object` (additive):

```wit
set-subject: func(name: string) -> result<_, invocation-error>;
set-subject-at: func(path: string, name: string) -> result<_, invocation-error>;
```

- For a principal with a subject, each **is** `set(name, text(subject))` / `set-at(path, name, text(subject))` of the
  frame's runs-as principal's real subject, through the same host code (`set_value` / `set_at_value`): the same grant
  check, function-purity refusal (`forbidden-side-effect`), non-reader answers, `final`, size and quota checks,
  creation admission, buffering, commit, lifecycle hook and auto-published event, and ADR-0046 atomic-invocation
  semantics. Nothing new is decided.
- In a `runs_as=owner`, hook or registrant frame the value is that principal's subject (the owner or registrant). No
  function writes the frame originator's real subject.
- For the **anonymous** principal the call takes the same write path a `set`/`set-at` of `text("")` would take, with a
  check-only flag that returns after the last check and before anything is staged or written: in `set_value` for the
  bound object, in `buffer_foreign_set` for a foreign path under atomic invocation, and in `write_object_props_as`
  (through `object_set_at`) for a foreign path under `conditional`, so the in-lock checks run as they would for `set-at`.
  It answers the first refusal that path gives, or `forbidden` ("the anonymous caller has no subject to write") where
  every check passes. Where the caller may not read the object at the path, the answer is the one an empty path gives.
  No hook fires and no event is published.
- **The functions return nothing of the subject, but the property then holds the real subject for every reader of it,
  the verb included.** On this host that is new: before this change a verb had no sanctioned way to read a real subject
  (`$owner` reads as none through `get`/`get-at`, `host/src/wasm_exec/props.rs:57`; a reserved ordering column answers
  an empty page, `host/src/wasm_exec/data.rs:1339`; `shape` lists names only; provenance is HTTP-only). Now any action
  verb granted `object`, whose caller may write a property the verb can read back, learns that caller's real subject
  in two calls (`set-subject`, then `get`). The draft requires the function and says so ("the functions add a
  convenient way to learn the caller's real subject"). Granting `object` to an action verb is, for callers with write
  authority, a grant of their identity; [restact#166](https://github.com/restact/restact/issues/166) proposes sealed
  subject values to close this. An anonymous `set-subject-at` answers `forbidden` ("no subject to write") even
  where a `set-at` by the same principal would answer `quota` at the storage residency cap; accepted, since anonymous
  can never write a subject.

`object-set-subject` is advertised unconditionally, like `object-remove`.

### D8. Process isolation

The worker runs the whole invocation tree (`host/src/process_exec.rs:1-9`), so it meets frames of owners the parent
cannot know in advance (a `*:verb` pattern, a hook, a `runs_as=owner` switch). It therefore computes pairwise subjects
itself, with the same `identity::Host` code as the in-process backend:

- `WireRequest` gains `identity_key_b64` (a `Zeroizing<String>`, absent when disclosing), `identity_disclose_real`
  (absent = false) and `identity_claims` (absent = empty). Absent fields fail closed: a worker given a request
  without them traps on `subject()` rather than disclose. The key travels on stdin like the compile-cache key
  (ADR-0119 D3), never in the environment, and the worker never reads it from the store.
- The worker **keeps the full real principal** (`subject`, `roles`, `scopes`, `groups`, `claims`, `actor`). It needs
  each of them for authorization and records: the `owner`, `sub:` and `prop:` matchers compare the real subject;
  `role:`, `scope:`, `group:` and `claim:` read the rest; a create stamps `$owner` with it; provenance records it; the
  quota tenant and the page-token cursor binding use it; `set-subject` writes it; the auto-published event's `subject`
  member carries it; delegation checks read the actor. The guest-facing
  `actor()` is still `delegated`, computed from the real actor.

This departs from the issue's comment that the worker should receive only pairwise values "so a guest that escapes into
the worker finds no real subject". That is not achievable while the worker authorizes as the caller and opens the
shared store with the server's authority (`FsStore::open_for_worker`, or the inherited `RESTACT_DATABASE_URL`) and no
OS confinement: an escaped guest can already read every object, every `$owner`, every `prop:` value and the key file
or row. Hiding the caller's subject from `WireRequest` would cost a re-architecture and buy nothing. What the design
holds: the guest-facing surface is pairwise on both backends by construction, and the key is not in the worker's
environment. OS-level confinement of the worker, where the intent becomes achievable, is a follow-up issue.

### D9. Native verbs read what guest verbs read

`NativeCtx` (`host/src/wasm_exec/native.rs`) answers each identity accessor the way the `identity` interface answers
a guest in the same frame (D4): `subject()` and a granted `invoker()` are pairwise over the native verb's own owner
(its `NativeVerbSpec` policy owner, `HostState.owner`), `claim()` passes only operator-listed names (D5),
`actor()` reads `delegated`, and all of them read real values when the operator discloses (D1). The reason is
composition: whatever a native verb returns reaches every verb that may compose it, so a native verb that returned
the real subject handed it to uploaded code, as the demo `sys:objects` did. Keying on the native verb's own owner
keeps D4's rule that a frame's values depend on the verb that runs in it: a native verb and an uploaded verb of one
owner read one identifier for a caller, and a native verb recognizes a caller the same way whichever verb composed
it.

Server code keeps the real identity under names that say so: `real_subject()`, `real_claim()`, `real_invoker()`
(still gated by `invoker_grant`), `real_actor()` and `real_principal()`, the old `principal()`, renamed so that
`principal().subject` is not a way round the default. Their documentation says the value is for server-side use
and must never reach a verb an untrusted party wrote: not its output, a property such a verb may read, an event, or
a composed input. A native verb that names its caller for a `prop:` matcher uses `set_subject` or `set_subject_at`
(D7). `header()` stays raw; an identity-bearing header falls under the same rule.

`subject()` and `invoker()` return a `Result`. With no key and no disclosure (a fault, after D3) they return
`internal`, and the invocation fails with `internal` even if the handler ignores the error, so a fault never becomes
a real value or a misleading none, just as a guest's trap cannot. Once it has happened, the frame's later writes,
publishes and composes are refused with the same error and `block_on` drops its future unrun, because a guest stops at
its trap; the buffered writes are discarded. Effects before the fault stay, as a guest's do before a trap: under
`conditional` a foreign `set-at` has already written through. An anonymous principal reads none and needs no key.

Stock native verbs are owned by `anonymous` and read D2's anonymous-owner form. No credential can name `anonymous`
and `restactd reown` cannot give a verb to it, so that namespace is shared only with verbs that anonymous callers
deployed while a host ran without authentication. Changing a native verb's owner in code changes the identifiers it
reads, as a reown does.

This restores ADR-0109 D11's sentence "native verbs see what guest verbs see", which this ADR first amended, and
ADR-0052 §2's single implementation of the identity capability. A native verb that composes an uploaded verb gives
that verb's frame its own pairwise values, as before.

### D10. No guest-visible detail names a principal

**Rule.** No refusal or error detail built in the execution engine (`host/src/wasm_exec.rs` and `host/src/wasm_exec/`)
interpolates a principal's subject. Those details reach a guest through `invocation-error` (a script runner throws the
host message verbatim; an uncaught error in a child frame becomes the parent's `compose` error), so today a verb holding
only `compose`, or `object` with a caller who may not write, learns its caller's real subject from one refused call,
which the draft's analysis does not allow for (it says such a verb can confirm a guessed subject, not learn one). The
engine's messages become `may not …`. The rule has no exceptions inside the engine, including the two
messages only the data plane reaches today (delete, owner change), because the write core is shared and the next
caller may be a verb. Fifteen sites carried the pattern when this was written; the rule, not a list, is the
contract.

Two tests hold it: a table-driven sweep (every refusal cause of `set`, `set-at`, `set-at-if`, `remove`, `remove-at`,
`set-bytes`, `set-bytes-at` and a composed execute check, on both backends, from a Wasm, a JavaScript and a Python
verb, plus a parent holding only `compose` whose child's write is refused) asserting the guest-visible message never
contains the caller's real subject; and a static guard in the style of `host/tests/adr0100_b6_c7b_print_allowlist.rs`
that fails on a refusal-shaped literal beginning with a quoted interpolation (`'{…}' may not`) in those files, and on a
`.label()` call there outside an allow-list of its non-detail uses (log lines, `$owner` stamps, quota keys).

HTTP-only refusals outside the engine (`host/src/invoke.rs:966`, `host/src/management.rs:744, 1490, 3078`,
`host/src/sub_tokens.rs:374`) answer only the caller about itself and stay.

### D11. Where else a guest can still see a real subject

- **Hook input and event payloads** carry `subject` and `actor` in real form (`write_event_payload`,
  `host/src/wasm_exec.rs:1052`; `with_actor`), and a subscription delivers the event to a verb as input. The draft
  decides this: [restact#151](https://github.com/restact/restact/issues/151) is settled by
  [restact#162](https://github.com/restact/restact/pull/162) (spec commit a6179a6): hook input and event payloads
  name the writer by real subject, never a pairwise one, and restactd already complies (`wasm_exec.rs` ~1060-1090). A
  hook fires synchronously inside the write, so under `conditional` consistency a verb's `set-at` can run an owner's
  hook that stores the real subject, and the verb reads it back in the same invocation. The precondition is D7's, so
  this adds no exposure.
- **`set-subject` followed by `get`**, for an action verb granted `object` (D7). Required by the draft.
- **Values a client stored** in properties the verb may read.

`$owner` is not a channel on this host: a host test pins that it stays unreadable through `get`, `get-at`, `query`
(as order column and in a predicate) and `shape`.

## Alternatives considered

- **An unkeyed hash, or a key per verb rather than per owner.** The draft forbids the first (a subject is guessable)
  and the second would stop an owner's verbs sharing per-caller data.
- **Generate a key over existing data silently.** Rejected by the maintainer: it orphans every identifier verbs stored,
  with no error. The boot refusal costs every existing deployment one operator act on upgrade.
- **No key id (data and no key: refuse).** One mechanism fewer, but a lost key and a never-created key look the same,
  so the refusal's remedy (create a key) orphans data in the lost case, and a restore that pairs data with the wrong
  key boots silently. The key id costs one small artifact and one method pair per store.
- **Require the key even when disclosing.** Rejected: it would block an operator who wants the old behaviour from
  upgrading with one setting. The cost: a disclosing host over old data runs keyless, and turning disclosure off later
  meets the refusal then, which is the right moment.
- **A one-boot environment acknowledgement (`RESTACT_IDENTITY_KEY_CREATE=1`) instead of a command.** Smaller, but
  sticky: left set, it would silently replace a lost key on a later boot. **Manual creation only** is smaller still,
  but the container image is distroless (no shell) and a hand-made file has to get the mode and owner right.
- **An operator-supplied key file (`RESTACT_IDENTITY_KEY_FILE`).** Not needed for the default and adds a second source
  every node and worker must agree on; a store-held key keeps PostgreSQL nodes in step by construction. It can be added
  later without changing the derivation.
- **The worker sees only pairwise values (precomputed by the parent).** Not achievable (D8): the owners a tree reaches
  are known only as it runs, and the derivation puts the owner first, so no per-subject partial state can be shipped.
  A precomputed table over every deployed owner is unbounded and still misses registrant principals; an IPC oracle in
  the parent is a new bidirectional protocol and, while the worker can read the key file, buys nothing.
- **The worker loads the key from the store**, as it does the page-token key. Equally small, but one more store read per
  worker spawn (a `SELECT` on PostgreSQL). Stdin was chosen.
- **The checkpoint carries the key.** It would move a deployment without a manual step, but a snapshot would then carry
  a secret. With the key id the manual step fails loudly instead of silently.
- **An `IdentityConfig` setter on the executor.** A forgotten call site (the worker, the process executor's inner
  executor) would trap every `subject()` in production. A constructor argument makes the compiler find them.
- **Anonymous `set-subject` checked against the buffered path's call-time checks at both levels.** Less code, but under
  `conditional` it skips the in-lock checks a real `set-at` runs. The check-only flag on each real path gives the same
  answer by construction.
- **Withholding lists for roles, scopes and groups now.** The draft makes them a MAY and the issue's tests do not need
  them; deferred to a follow-up issue so this change stays one decision.
- **Native verbs read the real identity** (D9 until 2026-11-18). Server code needs no protection from itself, but
  what a native verb returns is read by every verb that may compose it, so the real subject reached uploaded code
  through `sys:objects`.
- **Pairwise over the composing verb's owner.** A composer would learn nothing from a native verb's output, but the
  native verb would see one caller as a different identifier on each path: a per-caller limit it keeps resets when
  the caller composes it through a verb of their own, data it stores under `subject()` carries a composer's
  identifiers to other readers, and the rule would depend on the call path, which D4 avoids.
- **Pairwise over the root frame's owner.** An intermediate verb would read the root owner's identifier for the
  caller, a link across two owners the caller never made.
- **A namespace per native route, or one fixed owner for all native verbs.** Changes D2's derivation, which a second
  implementation matches byte for byte, and breaks parity with uploaded verbs of the same owner; composers of one
  route still share its identifier.
- **A `NativeVerbSpec` flag that makes one verb's accessors real.** The flag at the registration site would change
  what `subject()` means at the call site; a `real_` name is visible where the value is used.
- **Keep `principal()` with a pairwise subject.** A `Principal` with a substituted subject, handed to a policy check,
  could match a `sub:` matcher naming a different person whose real subject is that string.
- **Answer none, not an error, with no key.** A misleading none, which D4 refuses for guests.
## Consequences

- **Every verb's per-caller data keyed by `subject()` stops matching** on a host that upgrades with disclosure off: the
  identifiers are new. Data keyed by roles or by input is unaffected. Verbs that compare `subject()` with stored account
  names get no match and must read `subject-kind()`.
- **Every existing store refuses to boot** after the upgrade until the operator runs `restactd identity-key create` or
  sets `RESTACT_IDENTITY_DISCLOSE_REAL=1`. A fresh store creates its key silently. Developer PostgreSQL databases and
  test harnesses that reuse a store with data meet the refusal too.
- On the memory store the key lives as long as the process, like the data, so identifiers change on restart.
- `WireRequest` gains three internal fields; the worker's environment is unchanged. The executor constructors gain one
  argument.
- The two script runners, the wasm-runner pair and every example's generated bindings change, so the runner shas and
  any `RESTACT_JS_RUNNER_SHA`/`RESTACT_PY_RUNNER_SHA` pin change. A restactd release ships the new `js_runner.wasm`
  for restact/restact-js to re-pin. A host that keeps an older stored runner advertises the new tokens while its
  scripts have no `caller.subjectKind` or `obj.setSubject`; the tier docs say so.
- The Rust SDK gains `caller::subject_kind`, `object::set_subject` and `object::set_subject_at` (a minor version).
- Engine refusal details no longer name the caller (D10); data-plane answers built by the shared write core change with
  them.
- A principal admitted for verb `write` can replace a verb's code. The owner stays, so the new code reads the owner's
  pairwise identifiers (the draft scopes identifiers to the verb's owner, not its author).
- Running PostgreSQL nodes do not re-read the key id, so after a `--replace` while nodes run, two nodes can give one
  caller different identifiers until each restarts. A follow-up issue tracks it.
- The embedding API changes: `NativeCtx::subject()` and `invoker()` return `Result`, `principal()` is now
  `real_principal()`, and `claim()` and `actor()` return less with no compile error. A native verb that audits or
  keys server-side records by the real subject switches to `real_subject()`; one whose identifier a verb may read
  keeps `subject()`. No alias is kept.
- Native verb outputs that carry `subject()` change value; the demo `sys:objects` returns the caller's identifier
  for owner `anonymous`.
- After release, the registry rows `identity-subject-kind`, `identity-real` and `object-set-subject` move from
  `reserved` to `provisional`, and concepts.md loses its "the reference host does not yet do this" notes
  (a restact/restact PR).

### Migration note

Before upgrading a deployment whose verbs store data under `subject()` (per-user records, quotas, block lists), decide
the setting:

- To keep the old behaviour, set `RESTACT_IDENTITY_DISCLOSE_REAL=1` before the first boot of the new build. Verbs keep
  reading real subjects; discovery advertises `identity-real`.
- To adopt pairwise identifiers, run `restactd identity-key create` with the server stopped, then start it. Data keyed
  by real subjects no longer matches: an owner who needs it migrates it with a verb run under
  `RESTACT_IDENTITY_DISCLOSE_REAL=1` that reads both forms, or re-keys it as callers return.
- A verb that names its caller in a property for a `prop:` matcher must switch from `set(name, subject())` to
  `set-subject(name)`; with a pairwise subject the old code locks the caller out with no error.
- Back up the key with the data (`<data-dir>/identity.key`, or `host_keys` in `pg_dump`). A checkpoint carries only its
  id; restoring elsewhere needs the key put in place first.
- Reassigning a verb to another owner (`restactd reown`) changes the identifiers its frames read (draft-byrd-restact-
  delegation-00, "Pairwise subjects").

## Channel reach

- **HTTP API:** discovery gains `identity-subject-kind` and `object-set-subject`, and `identity-real` when disclosing.
  No route, status or body shape changes, except refusal detail text from the shared write core (D10). Verb outputs
  that echo `subject()` change value. Native verb outputs that echo `subject()` change value too (the demo `sys:objects`).
- **`restact mcp` bridge:** no code change; it builds tools from discovery. Its embedded authoring guide
  (`cli/src/mcp/guide/authoring-js.md`, compiled into the bridge) describes `caller.subject()` and gains
  `subjectKind`/`setSubject`. Its M11 section in `m10-auth-delegation.sh` reads `subject()` to prove which token was sent.
- **`plugins/` skills:** the script-verb contract and discovery cheat-sheets, the `whoami` templates, the policy
  cheat-sheet's `prop:` pattern (use `setSubject`), the vendored x-restact schema copies and the embed-host skill's `NativeCtx` rows.

## Residual risk

- **An escaped guest in an isolation worker** reads every real subject in the store and, with the worker's credentials,
  the key (D8). Unlike the page-token and compile-cache keys, this key cannot be rotated without orphaning every
  identifier, so a worker escape has a cost that rotation does not undo.
- **Whoever obtains the key** can confirm a guessed subject against every identifier derived with it, and link verb
  data keyed by pairwise subjects to `$owner` values in the same store. The key is in the data directory, in
  `pg_dump` output and in operator backups.
- **Pairwise is not anonymity.** An owner recognizes a returning caller. Two owners can link a caller through roles,
  groups, scopes, listed claims, timing or input (the draft's security considerations); groups cannot be withheld until
  the follow-up lands.
- **Verbs still learn real subjects** through hook input and event payloads (D11), through
  `set-subject` followed by `get` (D7, new on this host), and through values clients stored.
- **A partial PostgreSQL restore** that keeps the target's `host_keys` with another database's data keeps a key and id
  that agree with each other, so the mismatch is not detected.
- **A key row edited by hand without its id** makes every node refuse at its next boot. (`--replace` while PostgreSQL
  nodes run is under Consequences.)
- **A native verb that returns an identifier** gives every verb that composes it the same identifier for a caller,
  so two owners whose verbs compose one native verb can link that caller, as with any verb that returns its
  `subject()`. Stock native verbs share the `anonymous` namespace with verbs anonymous callers deployed on an
  unauthenticated host.
- **The `real_*` accessors and `header()`** are server code's to misuse: a native verb that returns
  `real_subject()`, `real_principal()`'s fields or a raw identity header hands the real identity to its composers.
  The names and their documentation are the only guard.
- **A flipped disclosure setting on an empty store** is not detected: a record may exist on an empty store, and a boot
  over no data replaces it with the configured mode, because nothing was written under it. A store that holds data
  but has no record adopts the configured mode at its first boot. A boot that read no record claims it
  insert-if-absent and reads it back, so two PostgreSQL nodes that both read no record under different settings do
  not both win: the loser refuses and the winner's record stands. A node that read a record on an empty database
  replaces it, so staggered boots over an empty database can still flip. A PostgreSQL node that is not restarted after `identity-key mode` keeps serving under the
  setting it booted with; the record is read only at boot.

## References

- draft-byrd-restact-protocol-00 §"Caller Identity" and §"Security Considerations" (restact/restact a0822e8);
  draft-byrd-restact-objects-00 §"Object Data Access"; draft-byrd-restact-delegation-00 (actor value form, "Pairwise
  subjects").
- registries/feature-tokens.md rows `caller-identity`, `identity-subject-kind`, `identity-real`, `object-set-subject`,
  `identity-invoker`, `identity-actor`.
- ADR-0027, ADR-0039, ADR-0042, ADR-0044, ADR-0046, ADR-0071 A4 (the page-token key pattern), ADR-0084, ADR-0109 D11,
  ADR-0052 §2, ADR-0116, ADR-0119 D3 (a secret on the worker's stdin), ADR-0125, ADR-0174 (the keyless `internal` precedent).
- restactd#1495 and its three comments; restact/restact#150, #151, #152, #155, #156; restact/restact-js#100.
- RFC 2104 (HMAC), RFC 4648 §5 (base64url).

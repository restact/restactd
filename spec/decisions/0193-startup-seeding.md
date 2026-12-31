---
status: accepted
supersedes: [132]
amends: [24, 25, 47, 85, 118, 123, 135, 145]
summary: >-
  RESTACT_SEED_DIRS lists directories, each with a restact-seed.json manifest of verb and object entries. At boot and
  on reset the host checks every manifest before writing, then deploys and writes in order as the anonymous principal
  through the HTTP validators, verb section and binding gate. A route or anchor another owner holds is refused; grants
  are opt-in. It replaces RESTACT_EXAMPLES.
---
# ADR-0193 — Startup seeding from operator directories: `RESTACT_SEED_DIRS` (restactd#2000)

**Status.** Accepted 2026-12-09 (proposed 2026-12-08). **Date:** 2026-12-08 · **Supersedes:** ADR-0132 · **Amends:** ADR-0024 and ADR-0025 (their
example verbs are seed content), ADR-0047 (what a reset re-runs; a check before the wipe), ADR-0085 (the bootstrap note becomes
the seeder), ADR-0118 D11 (where the audit's seeds come from), ADR-0123 (the trusted source window covers operator seed files),
ADR-0135 D2 (seeding has no layout defaults), ADR-0145 D5 (seeded verbs are the boot verbs) · **Feature token:** none ·
**Driven by:** restactd#2000, restactd#2001.

## Context

- `host/src/bootstrap.rs` hard-codes demo content: two demo verbs, six example scripts from `RESTACT_SITE_DIR/examples`, two
  renderers and eight `docs/<stem>` objects named in `SEEDED_DOCS`, switched by `RESTACT_EXAMPLES` (ADR-0132) and located by
  five more variables.
- It deploys through `exec.deploy` and writes through `exec.object_put` directly: none of the upload's or the data-plane PUT's
  validation, no verb section, no object-binding gate, and `commit_wasm` overwrites the owner of whatever holds the route.
- Moving the built-in site out of the host (ADR-0194) moves the example scripts too; the test harness needs the same seeded
  state from wherever they land.
- Operators cannot preload verbs and data from a mounted directory, as an init container would.

## Decisions

### D1 — One variable, no defaults
`RESTACT_SEED_DIRS` is a PATH-style list (`:`). Unset or empty seeds nothing, in every layout. An empty element, a duplicate
directory, a missing directory or a missing manifest refuses boot. `RESTACT_EXAMPLES`, `RESTACT_DEMO_WASM`, `RESTACT_DOCS_DIR`,
`RESTACT_RENDER_WASM` and `RESTACT_RENDER_PDF_WASM` are removed; a leftover is ignored.

### D2 — The manifest
Each directory holds `restact-seed.json`: `{"restact_seed": 1, "entries": [...]}`, strict JSON, unknown fields refused, at most
1 MiB and 4096 entries. A verb entry carries the `POST /act/modules` parameters by their HTTP names (`verb`, `kind`, `exec`,
`calls`, `compose`, `object`, `event`, `llm`, `produces`, `fuel`, `mem_mb`, `wall_ms`, `description`) and a `module` path whose
extension sets the media type and the cap (`MAX_MODULE_BYTES` for wasm, `MAX_SOURCE_BYTES` for scripts). Two defaults differ from
HTTP: the policy is `default_for("anonymous")` with `exec` replacing `execute`, and every grant defaults to `deny`.
`runs_as`, `invoker`, `input_schema`, `output_schema`, `requires`, `http` and `owner` are refused, and so is root scope. An object entry carries `members` (the data-plane PUT member rules; `$policy` allowed;
`$owner`, other `$` names and `null` refused) and `text` (member name to a UTF-8 file); its path passes the data plane's path
check. A seed cannot create a secret (ADR-0087). A route or path declared twice is refused.

### D3 — Confinement
Each directory is its own root. Paths are relative with normal components only. On Linux each file opens with `openat2`
beneath the root (`RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS`, non-blocking); elsewhere it is canonicalised under the root before
opening. It must be a regular file and is read up to its cap. The host never writes a seed directory.

### D4 — Plan, then apply
The plan reads and validates everything with the validators the HTTP plane uses (one shared module), records each file's sha256,
and writes nothing. The apply runs entries in list order after the runners register, reading each file once and checking its
hash. A verb's owner is checked and its code compiled outside every lock; then, inside the verb section with the anchor held, the
owner is checked again, the object-binding gate runs as the anonymous principal, and the deploy commits. The deploy proceeds only
when the route is absent or owned by `anonymous` and the gate admits the anchor. An object write goes through `object_put` as the
anonymous principal: the ACL (without the mark of D11), the creation gate (except the list of ADR-0085 D8), the ancestor guard, hooks
and events, as any write. No deployer is recorded
(ADR-0089). A verb entry at a native verb's route, or under a native that denies shadowing, fails as the HTTP deploy is
refused (ADR-0052).

### D5 — Failure
A plan error refuses boot (exit 1) and writes nothing. An entry marked `optional` is skipped when its file or language tier is
absent and only warned about when its apply fails. Any other entry's failure refuses boot; entries already applied stay and are
applied again next boot. On PostgreSQL that stops the booting node only.

### D6 — Reset (amends ADR-0047)
The reset plans before it wipes. A plan error refuses the reset with `500 internal` and wipes nothing. A required entry that
fails after the wipe answers `500 internal`, says the store was reset, and the host keeps serving.

### D7 — Audit (amends ADR-0118 D11; replaces ADR-0132 D2)
`restactd audit` builds its seeds from the same plan. An exact seed, its `$policy` included, or a caller's instance under an
exact seeded binding object, is `host-bootstrap` and not counted. A plan error exits 1.

### D8 — Logs
One `seed: <dir>: verbs …; objects N; skipped K; failed F` line per directory, carrying routes and counts only. A prepare-phase
failure (compiler or validator output) is logged on the non-exported guest boot target (ADR-0100 rule 8); every other skip or
failure on the boot target. Fields are escaped; member values are never logged.

### D9 — Trusted source window (amends ADR-0123)
A seeded script is validated under the fixed seed backstop, not the upload window: it is operator configuration read at boot or
reset, never request content. The `Executor` gains `prepare_source_trusted` so the window applies before the verb section.

### D10 — No feature token
Nothing a client sees changes.

### D11 — A caller who is not signed in does not own seeded content
On a host with authentication the seeder marks each object it writes, the `strict` anchors of seeded verbs included, with the
host-owned attribute `$seeded`. Where a marked object's policy decides, for itself or for what lies below it, `owner` in the
`write` or `delete` list admits no caller who is not signed in, and such a caller has no owner's authority over that policy. So a
public verb cannot change seeded content for them. An entry that means to allow it says `"write": ["public"]`. The seeder is
judged without the mark: it rewrites its objects at each boot, creates below a seeded folder and deploys at a seeded anchor.
Reading is not affected. The mark shows in no representation, event, size count or audit comparison (D7), and no client and
no verb can set or remove it. A host without authentication sets no mark, and its apply takes an existing one off: there every
caller is the anonymous owner.

## Threat model
The seed directory and the variable are operator authority. A caller, a verb or an object value cannot change what is seeded.
A caller holding a route or anchor that a later entry names makes the entry fail and keeps what it holds. A third-party bundle
acts within the anonymous principal's authority: it owns the accessors and hooks below the anchors it owns, and under `strict`
binding it cannot bind to another owner's anchor. It cannot deploy at root scope, run as owner, take an invoker grant, declare an
HTTP verb, name an owner, enter the `@` namespace, touch a secret, or read outside its directory, and it has only the
grants it lists. Confinement is a security property: a `text` member publishes a file's contents: `anonymous` owns
what is seeded, so everyone may read it unless the entry sets `$policy`. On a host with authentication, a caller who is not signed in
cannot change it through a verb (D11).

## Alternatives considered
- **Keep `RESTACT_EXAMPLES` and rename its paths.** Rejected: demo code stays in the host.
- **Seed over HTTP after boot.** Rejected for boot: it needs a credential, leaves the routes unclaimed until it runs, is not
  re-run by a reset, and cannot produce anonymous-owned content under auth. Kept as a follow-up for remote hosts.
- **One root directory.** Rejected: checkout artifacts and pages would make the repository the root.
- **Directory convention.** Rejected: `{id}` and `:` in filenames, no place for options.
- **YAML or TOML.** Rejected: implicit typing changes member values.
- **Direct store import.** Rejected: skips validation, the ACL, hooks and events, and diverges across backends.
- **HTTP's grant defaults.** Rejected: nobody can narrow a seeded verb at runtime, so the manifest should list what it asks for.
- **Best-effort only; overwrite whatever owns the route.** Rejected as defaults; `optional` keeps the first.
- **Create the anchor inside the verb section.** Rejected: the section holds the anchor's lock and the object write takes it
  again (self-deadlock). The gate's re-read under the lock gives the same guarantee.
- **Seed as the operator subject.** Deferred to the owner option.
- **`owner` never admits a caller who is not signed in.** Rejected: a public verb that writes one new object in several calls would
  be refused after the first.
- **Mark what callers who are not signed in create, and protect the rest.** Rejected: every executor and worker would have to
  know whether authentication is configured, and each place that creates an object would need the mark.

## Consequences
- The host keeps no demo content; the example content is four manifests.
- Seeds pass the HTTP plane's validation, verb section and binding gate; a foreign route or anchor is refused at the next boot.
- Suites set `RESTACT_SEED_DIRS`; two log greps change; `scripts/seed-docs.sh` is removed.
- One new `Executor` method, on both executors.

## Channel reach (consumer ADR-0052)
HTTP API: no change. `restact mcp`: none. `plugins/`: the configuration cheat-sheets change their variable list.

## Residual risk
- No permission check on a seed directory; mount it read-only.
- Off Linux, or on a kernel without `openat2`, a swap between canonicalisation and open; hard links into the root on every system.
  Both need write access to the directory, which is already trusted.
- A required failure leaves earlier entries applied.
- All seeded verbs share the anonymous owner's pairwise namespace.
- Seeded binding anchors hide their callers' instances from the audit as `host-bootstrap`; a bundle naming broad anchors hides
  whole collections from it.
- No total size cap: 4096 entries of up to 10 MiB each can make boot slow or large.
- Nodes booted with different manifests: the last boot wins per entry.
- Only seeding sets the mark of D11. Another object that `anonymous` owns, such as one written without authentication, admits every
  caller who is not signed in where its policy says `owner`. `POST /admin/reown` gives it an owner.
- `owner` in the `read` or `list` list of a seeded `$policy`, or as the `exec` of a seeded verb, admits exactly the callers who are not
  signed in. An entry that keeps something private names a `sub:`, `role:`, `group:`, `scope:` or `claim:`.

## References
ADR-0023, ADR-0024, ADR-0025, ADR-0030, ADR-0047, ADR-0085, ADR-0087, ADR-0089, ADR-0100, ADR-0118, ADR-0123, ADR-0132,
ADR-0135, ADR-0145, ADR-0164, ADR-0173, ADR-0181, ADR-0190, ADR-0194; restactd#2000, restactd#2001.

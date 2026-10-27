---
status: accepted
amends: [111, 124, 125]
summary: >-
  restactd reown moves ownership without a running server, through the engine POST /admin/reown
  uses: the same validation, selection, per-verb record change and one object owner write. On a
  filesystem store it holds the data-directory lock; on PostgreSQL it runs beside live servers as
  one more node and notifies them. Provenance and the audit line name the actor restactd:reown.
---
# ADR-0131 — Offline reown: `restactd reown` (restact#392)

Proposed 2026-10-27; accepted 2026-10-27 (Chris), with residual risk 2 made a refusal (D5). Not
implemented. Driven by restact#392, the offline half; the audit half is
ADR-0124 D1's `restactd audit ancestry`. Amends ADR-0111 (a second, local door to D3's recovery that
`RESTACT_ADMIN_REOWN` does not gate, and the provenance subject it records; D1, D6), ADR-0124 (its
list of commands; D1) and ADR-0125 D1 (a dry run reads without the lock; D3). It uses ADR-0125 D4's
exit codes and ADR-0118 D6's anchor rule as they stand. No feature token and no discovery change,
and nothing here changes the draft, the WIT package, the x-restact schema or a registry: the command
runs where the store is and has no network surface. restact#391 (ADR-0129) changes the object owner
write that D2 makes the single write site for both doors.

## Context

ADR-0111 made ownership fixed and gave operators `POST /admin/reown` to recover it. The route is on
only when `RESTACT_ADMIN_REOWN` names `sub:` operators and authentication is configured, and the
caller needs a bearer for one of them. When no operator credential can reach it (the variable is
unset, the identity provider is down, the operator account is gone), the recovery left is
`/admin/reset` or editing the store by hand. ADR-0118 D11's audit points at the same route for its
remediation, so it has the same gap. ADR-0124 kept argv for one-shot commands and listed an offline
reown as a later one; ADR-0125 built the data-directory lock and the exit codes with it in mind.

The HTTP path is not callable without a server today. `host/src/admin_reown.rs` holds validation,
selection and the loop (`reown_blocking`) over an `AppState`. The verb change is `Executor::reown`,
which `WasmtimeExecutor::reown` (`host/src/wasm_exec/manage.rs`) implements together with
re-indexing the node's registry. The object owner write is one `put_attrs` inside
`coordinator.with_locks` (around `admin_reown.rs:264`). restact#391 keeps a per-owner object count
and moves it in that write through `Store::put_attrs_owner_move`, so a second write site would let
the count drift.

The two stores differ in what a running server holds. A filesystem server caches the manifest,
registrations, grants and the object index in memory and is the store's only writer (ADR-0125 D1).
A PostgreSQL node keeps no store cache, but each node holds a registry, which reloads a route on a
`restact_deployments` notification and on a periodic reconcile (ADR-0050).

An offline reset stays out of scope.

## Decisions

### D1. The command

```
restactd reown --from SUBJECT --to SUBJECT --path PATH [--subtree] [--dry-run] [--yes] [--json]
               [--no-secrets]
```

- The flags are the HTTP body's members under the names `restact admin reown` uses, so a runbook
  line reads the same for both doors. `--path` is required, as `path` is in the body (ADR-0111,
  alternative 11). ADR-0124's grammar holds: clap 4 derive through `try_parse_from`, a value that
  begins with `-` only in the `--from=-x` form, a usage error exits 2 with clap's message on stderr,
  and no server setting comes from argv. `--no-secrets` sets nothing: it declares that the server
  runs without a secrets mount (D5).
- The values pass ADR-0111 D3's rules through the function the handler uses (D2), with the same
  reason text. A value the route answers `400` for exits 2 here before anything is opened.
  `from: anonymous` is allowed; `to` may not be `anonymous` or begin with `client:`.
- The command reads, through the server's own parsing functions, `RESTACT_DATA_DIR`,
  `RESTACT_DATABASE_URL` with its TLS rule and `RESTACT_PG_ALLOW_PLAINTEXT`, the PostgreSQL pool
  settings, and `RESTACT_SECRETS_URL` and `RESTACT_SECRETS_MOUNT` (D5). It reads no authentication
  setting and not `RESTACT_ADMIN_REOWN`, needs no token, and runs whether or not the server's
  configuration has authentication. Its authority is access to the store: write access to the data
  directory, or the credentials in the database URL.
- A real move asks first. Without `--yes`, when stdin or stderr is not a terminal, it exits 2
  before opening the store, with the message the client uses. On a terminal without `--yes` it
  selects first, then asks on stderr `Move <v> verbs and <o> objects that <from> owns under <path>
  to <to>? [y/N]`; any answer but `y` or `yes` exits 2 with `not confirmed; nothing was moved`. An
  empty selection asks nothing, and `--dry-run` never asks. `restore` has no prompt, but a reown
  cannot be undone by reowning back: the reverse move leaves `runs_as`, the invoker grant and the
  pauses cleared.
- The command builds no executor and no WebAssembly engine. It compiles and runs no verb, fires no
  hook and publishes no event.

### D2. One engine for both doors

A new module, `host/src/reown.rs`, holds everything both doors share. Neither door keeps a copy.

1. `ReownRequest::new(from, to, path, subtree, dry_run)` applies ADR-0111 D3's value rules.
   `parse_request` keeps the HTTP-only checks (content type, JSON shape, unknown members, boolean
   types) and then calls it. The command calls it after clap.
2. `selected` and `definition_selected` (with `registry::concrete_ancestor`, ADR-0118 D6) move
   unchanged.
3. `reown_verb_record(store, route, from, to)` does what `WasmtimeExecutor::reown` does before
   re-indexing: the point read, the owner check, the blob read before the write, the field changes
   (`owner`, `runs_as_owner`, `invoker_grant`, `paused` for a lifecycle hook, the delegation stamp)
   and the one `put_deployment`. It returns one of: not selected; refused before the write (a read
   error or a missing blob); the write was attempted and failed, so the outcome is uncertain; or
   moved, with the record, the blob and the `ReownVerbOutcome`.
4. `move_object_owner(store, coordinator, path, from, to, updated_by)` is the object step: the
   object's lock, reload, re-check `$owner == from`, `$owner := to`, the provenance stamp and the
   write. It returns whether it moved the object. This is the only object owner write in the host.
   restact#391 switches its `put_attrs` to `put_attrs_owner_move` once, and both doors inherit it.
5. `run(env, request, progress, on_item)` is today's `reown_blocking` without the `AppState`: verbs
   then objects, each sorted, every verb inside `management::with_verb_key`, the secret-mount skip,
   dry-run counting, and `Progress` updated item by item. `on_item` is called after each item
   commits (or is selected, on a dry run). The command prints from it; the handler passes a no-op.
6. `Progress`, with `body()` (the HTTP `200` body) and `audit_message(operator, request, progress,
   part_way)`, the text of the audit line.

The engine takes the registry as a narrow trait with one method, so the server passes its executor
and the command passes a store-only wrapper. `Executor::reown` keeps its signature, and the process
isolation executor keeps delegating to its parent's, so both executor backends run the same code.
`WasmtimeExecutor::reown` becomes a wrapper over `reown_verb_record`: it re-indexes after a move,
and after an uncertain write or a failed re-index it reloads the route; in each case it then calls
`notify_registry_change`. The command's wrapper calls `notify_registry_change` after a move or an
uncertain write and drops the blob.

Illustrative only. The names and exact types are the implementer's.

```rust
pub(crate) trait MoveVerb {
    fn move_verb(&self, route: &str, from: &str, to: &str)
        -> Option<Result<ReownVerbOutcome, DeployError>>;
}
pub(crate) struct Env<'a> {
    pub store: &'a dyn Store,
    pub coordinator: &'a dyn Coordinator,
    pub verbs: &'a dyn MoveVerb,
    pub secrets_mount: Option<&'a str>,
    pub updated_by: &'a str, // the HTTP operator, or "restactd:reown" (D6)
}
pub(crate) fn run(env: &Env<'_>, req: &ReownRequest, progress: &mut Progress,
                  on_item: &mut dyn FnMut(Item<'_>)) -> Result<(), String>;
```

`admin_reown.rs` keeps what only HTTP has: the gates, authentication, the operator match, the
blocking task with its span, the panic catch and the `tracing` call that writes the audit line.

The extraction lands first, as a change with no observable effect: `admin_reown_tests.rs`,
`adr0111_reown_log_lines.rs`, `object-binding-test.sh` and the conformance suite pass unchanged on
both executor backends. restact#391 edits the same line, so whichever merges second carries
`put_attrs_owner_move` into, or within, `move_object_owner`. The command does not land before the
extraction.

### D3. The filesystem store

The checks run in this order, and each runs before anything after it:

1. The store target, decided by the helper `checkpoint` uses and `audit ancestry` shares, with a
   PostgreSQL arm (D4). No `RESTACT_DATA_DIR` and no database URL exits 2 (an in-memory host has
   nothing durable to reown), and so does a database URL on a build without PostgreSQL.
2. `RESTORE-IN-PROGRESS.json`, readable or not, exits 1 and names `restactd restore`. Nothing is
   created first.
3. A data directory that is not a store root (missing, not a directory, no regular `format.json`,
   an unknown format) exits 2 and is left as it was. This comes before `FsStore::open`, which would
   write a missing stamp.
4. A real move takes the lock with `datadir_lock::acquire_offline(dir, "reown")`. When it is busy
   the command exits 6 and names the recorded holder; when the holder text reads `server`, the
   message adds that the move can go through the running server with `restact admin reown`. When
   the filesystem cannot lock, it exits 3.
5. A real move checks for the restore marker again under the lock, in case a restore started
   between steps 2 and 4, and exits 1 if it is there.
6. It opens `FsStore` with an in-process coordinator. The lock makes the command the store's only
   writer (a server's workers inherit the server's lock), so cross-process stripe locks add nothing.

The lock is held for the whole run, a terminal prompt included, with the holder text `reown`. A
server started meanwhile exits 1 naming `restactd reown`, and its restart policy retries.

A dry run takes no lock, as `audit ancestry` takes none: it opens the store the way a worker does
and only reads. Steps 1 to 3 still apply. Against a running server a dry run reads a moving store,
so it may select more or less than a real run later; the real run's lines record what moved. This is
the change to ADR-0125 D1, which has every offline command hold the lock.

### D4. PostgreSQL: one more node

Recommended, and decided here unless Chris rules otherwise: the command runs beside live servers
with no flag. It connects as a process-isolation worker does (`pg::connect_worker`: no migrations,
separate query and lock pools), and to the cluster it is one more node.

- Each object step takes the advisory locks every node's object writes take
  (`PgCoordinator::with_locks`), so a live data-plane write and the move serialize per object, and
  the reload and re-check in `move_object_owner` hold as they do on a node.
- Each moved verb is one record write followed by `notify_registry_change(route)`. Live nodes
  reload the route as they do after a peer's deploy, and their periodic reconcile catches a lost
  notification. An invocation already running finishes under the authority it started with.
- The PostgreSQL store keeps no object cache in a node, so nothing else needs telling.

That leaves the windows a reown on a peer node has (ADR-0111 residual risks 7 and 9), plus one: on a
single-node deployment the HTTP route's per-verb critical section covers the node's own deploys,
and the command, being another process, is outside it. The runbook says to run `--dry-run` again
afterwards, which selects nothing when the move held, and that a stopped cluster has no windows.

Before selecting, the command compares the database's `_sqlx_migrations` with the migrations built
into the binary. Every applied version must be one the binary knows, successful and with a matching
checksum, and every built-in version must be applied. Otherwise it exits 2: `this restactd build
does not match the database schema (database at <v>, build at <w>); run reown from the build the
servers run`. An older build would write an owner without moving restact#391's count, and a newer
one would fail part-way on a table that does not exist. The command never migrates.

A URL the server's TLS rule refuses exits 2 with the server's message. A failure to connect or a
failed query exits 1. Every message carries the URL through `telemetry::redact_url`.

### D5. What carries over

The verb change is one function on both doors (D2), so the pause, the cleared `runs_as`, invoker
grant and delegation stamp, and the kept history, `deployedBy` and policy actions are identical by
construction. A paused hook resumes only through an owner code act (ADR-0111 D4). On a filesystem
store the change goes live when a server next starts on the directory and loads the records; no
registry is running before then, and the in-process coordinator's notification does nothing. On
PostgreSQL each node applies it when it reloads the route; until then a node can still resolve a
hook or run an elevated verb from its old entry, the same window as a peer reown.

An object changes only in `$owner` and `$provenance`. No hook fires and no event is published.
Schedules, subscriptions, grants, sub-tokens, explicit `sub:` entries and byte tallies stay where
ADR-0111 D5 leaves them; the per-owner object count moves once restact#391 lands.

Secret-mount slots are skipped and counted, which needs the mount pattern. The command classifies
`RESTACT_SECRETS_URL` and `RESTACT_SECRETS_MOUNT` with the server's decision function and opens no
backend. A usable pair gives its pattern. A pair with one half missing, an unknown scheme or an
`http(s)` URL on a build without OpenBao exits 2, since the server would refuse to start with it.

The mount is never assumed absent (Chris, 2026-10-27). With both variables unset, the command
refuses unless `--no-secrets` declares that the server runs without a mount: it exits 2 before
opening the store, a dry run included, with
`restactd reown: no secrets mount is configured; set RESTACT_SECRETS_URL and RESTACT_SECRETS_MOUNT
as the server has them, or pass --no-secrets if the server runs without one`. `--no-secrets` with
either variable set exits 2 too, naming the variable that is set. One stderr line names the mount in
effect, or says `--no-secrets` declared none (residual risk 2).

### D6. The actor

Each moved object's provenance gets `updated: {"subject": "restactd:reown", "at": …}` with no
`actor`, and the audit line names `restactd:reown` as the operator. The label says what happened and
names no principal. It contains `:`, which ADR-0121 refuses in subjects from OIDC and the trusted
header unless `RESTACT_EXTERNAL_SUBJECT_ALLOW=colon` admits it, so by default only an HS256 token
signed with the server's secret can carry it, and that signer can already act as any subject.
Provenance is display-only and grants nothing (residual risk 8).

Every real move writes the audit line on stderr, finished or not, with the text the server logs for
an HTTP reown, from `audit_message`:
`warning: admin reown by 'restactd:reown': '<from>' -> '<to>' at '<path>' (subtree=<b>): <v> verbs,
<o> objects, <s> secret slots skipped[ (stopped part-way)]`. The command installs a stderr-only
operator-log layer at `warn`, so store and coordinator warnings raised during the run reach the
operator too, and it starts no exporter whatever the `OTEL_*` variables say.

### D7. Output

In text mode, stdout carries one line per item as it commits (on a dry run, as it is selected),
verbs then objects in the HTTP body's order, then one line when the run is done:

```
verb <route> runs-as-cleared=<b> invoker-cleared=<b> paused=<b>
object <path>
done from=<from> to=<to> path=<path> subtree=<b> dry-run=<b> verbs=<n> objects=<n> secret-slots-skipped=<n>
```

- Every field from argv or the store goes through `egress::escape_field`, so each is one token with
  no space or line break, and a crafted path cannot add a line or end one early. Booleans are
  `true` or `false`, counts are decimal. Each line is flushed as it is written.
- A dry run prints the same lines with `dry-run=true`. With no change to the store in between, a
  dry run's stdout and the real run's differ only in that field.
- Secret slots are counted and not listed, as on HTTP.
- The done line is printed only on success. After a failure stdout ends at the last committed item,
  stderr has the reason and the audit line, and the exit is 1.
- `--json` prints, instead, one line on success: the HTTP `200` body for the same request
  (`Progress::body`). On failure it prints nothing on stdout.
- Nothing secret is printed. The command reads no secret value, prints no object member, and
  redacts the database URL. The subjects it prints are the ones on its argv.
- Other stderr lines start `restactd reown: `. The new print sites join ADR-0100's allowlist.

When nothing matches, the command exits 0, prints the done line with zero counts, and says on
stderr `restactd reown: nothing matched: no verb or object under <path> is owned by <from>`.

### D8. Exit codes

ADR-0125 D4's table, as that ADR anticipated:

| Code | Meaning |
|---|---|
| 0 | Done, including a dry run and a run that matched nothing. |
| 1 | Could not complete: a restore marker; a store error before or during the move (stdout lists what committed, and the audit line ends `(stopped part-way)`); a PostgreSQL connection or query failure; a panic in the engine, caught, audited and reported. |
| 2 | Usage or configuration: bad flags; a value ADR-0111 D3 refuses; a real move without `--yes` off a terminal; a declined prompt; no store; a database URL on a build without PostgreSQL, or one the TLS rule refuses; a data directory that is not a store root; a partial secrets configuration; secrets settings neither set nor declared off with `--no-secrets`, or `--no-secrets` beside a set one; a schema mismatch. |
| 3 | The filesystem cannot lock. |
| 6 | Busy: a server or another command holds the data directory. |

Codes 4 and 5 are unused, since there is no bearer and no HTTP transport.

### D9. Trust

The threat model is untrusted uploads. What an uploader controls and this command reads: object
paths, verb routes, the attributes of objects it owns, deployment records' carried fields and verb
code. What it can gain:

- No code runs. Blobs are read only so that a verb whose blob is missing is refused as on HTTP;
  they are never compiled or executed.
- No forged output: D7's escaping keeps each field one token.
- No wider selection: selection is the literal prefix and the owner filter, the same function as
  on HTTP, and items owned by anyone but `from` are untouched.
- Code planted by `from` arrives neutralized. Nothing runs with `to`'s authority until `to`
  redeploys or re-registers.
- A forged lock holder text changes only a message or an exit code, and forging it takes write
  access to the data directory (ADR-0125 D1).
- No slot moves by omission: an operator who runs the command without the server's secrets settings
  is refused (D5), so a forgotten environment cannot hand `from`'s secret-mount slots to `to`, which
  ADR-0111 D5 forbids.

Argv and the environment are the operator's (ADR-0124 D1). No caller reaches the command over the
network, so the M3 posture, which governs HTTP callers, is not involved. The command adds a second
door that `RESTACT_ADMIN_REOWN` does not gate, and its gate is store access. That weakens no
invariant: whoever can run it with effect can already rewrite every owner, grant and deployment
directly, and the command does less, with ADR-0111's neutralizing steps. No verb runs, so C1 and C2
are untouched, and ownership is still fixed on both planes (ADR-0111 D1).

## Alternatives considered

1. **A second store path in the command** (a copy of the loop). Two selection implementations
   drift, and restact#391's count would move on one door only. Rejected (D2).
2. **Build a full executor in the command** and call `Executor::reown` as it is. It needs the
   engine and the page-token key, loads and compiles every verb, writes the module cache, and
   throws the registry away on exit. Rejected.
3. **A live path through HTTP**, as `checkpoint` has. It needs `RESTACT_ADMIN_REOWN` and an
   operator bearer, which is what the command exists to do without, and `restact admin reown`
   already covers it. Rejected.
4. **PostgreSQL: a flag, stopped servers, or a refusal** (exit 3, as `checkpoint` does). The
   command cannot tell whether servers run, so a flag checks nothing. Stopped servers are documented
   as the option without windows, but not required, since a running cluster takes the same risk
   from any peer reown. A refusal strands the operator with no credential, the case restact#392 is
   for. Not adopted (D4).
5. **Migrate from the command.** An operator tool would change the schema under running servers of
   another build. Rejected for D4's check.
6. **Another actor.** The OS user would publish local account names through `?meta=provenance`,
   and `$USER` is forgeable. An `--operator` flag is checked by nothing and would let the operator
   write a real principal's name into provenance. No stamp at all would hide an offline move from
   readers and make the stores differ from an HTTP reown. Rejected (D6).
7. **Its own exit code for "nothing matched".** A retry after a part-way failure rightly selects
   nothing and must succeed, and HTTP answers `200`. Rejected; the done line's counts tell.
8. **Busy as exit 1**, with the other failures. ADR-0125 D4 gives busy 6 for this command,
   `OfflineRefusal::exit_code` returns 6, and a script reads 6 as "stop the holder and retry" for
   all three commands. Not adopted.
9. **A dry run that takes the lock.** Previewing would need downtime. Rejected (D3).
10. **No confirmation**, as `restore` has none. Rejected (D1).
11. **Persist the secrets mount in the store, or assume none when the variables are unset.** The
    first changes the store format for one command. The second moves slots whenever the operator
    forgets the server's environment, which ADR-0111 D5 forbids. Rejected for the refusal and
    `--no-secrets` (D5; Chris, 2026-10-27), at the cost of one flag for operators without secrets.
12. **Text output only.** Scripts that handle both doors would parse two formats, and the parity
    test could not compare bytes. Rejected for `--json`.

## Consequences

- The HTTP route answers byte-identically; only its code moves (D2).
- `restactd` gains a second command that writes the store, beside `restore`, and ADR-0125 D4's
  table a third user.
- On PostgreSQL the binary reads `_sqlx_migrations`, so the command must come from the build the
  servers run. A rolling upgrade has a period in which one of the two builds refuses.
- The documentation gains the command beside `checkpoint` and `restore`, and the
  `RESTACT_ADMIN_REOWN` row and the reown route point to it as the fallback.

## Channel reach

- HTTP API: no change. `POST /admin/reown` keeps its gates, body and answers.
- restact-mcp bridge (`restact mcp`): no change. It has no reown tool, and the command has no
  network surface.
- `restact` client: no change. `restact admin reown` stays the HTTP door and shares the flag names.
- Plugins: `restact-builder`'s `restact-host-config-deploy` skill lists the `restactd` commands and
  gains this one. The `restact-client` skills name only the route. `make plugins-sync` and
  `make plugins-check` follow.

## Residual risk

1. **PostgreSQL windows.** A live peer's stale `set_policy` can undo a verb's move, a deploy on a
   node can race the record write, and a hook can fire once more from an unrefreshed entry
   (ADR-0111 residual risks 7 and 9). On a single node the command adds the deploy race the HTTP
   route's critical section would have covered. A second `--dry-run` shows whether anything was
   undone, and a re-run finishes the move.
2. **The secrets mount comes from the command's environment.** Slots cannot be told apart from
   other objects by their stored content, so the command trusts the mount the operator gives it. A
   forgotten environment is refused (D5). What remains is an operator who passes `--no-secrets` for
   a server that has a mount, or a pair that differs from the server's: either moves the slots the
   server would skip. The stderr line names the mount in effect, and the documentation says to run
   with the server's environment, as for `checkpoint`.
3. **No durable audit line.** It lasts as long as the stderr the operator keeps; the server's
   operator log and exporter never see it. Object provenance records the move; a verb record does
   not, as on HTTP.
4. **Not atomic** (ADR-0111 residual risk 4). An interrupted run leaves a partial move; stdout
   lists every committed item, and a re-run finishes.
5. **Demo routes revert.** Bootstrap re-deploys them as anonymous-owned on start (ADR-0111
   residual risk 10), and an offline move of one is undone at the next start.
6. **A dry run beside a live filesystem server is a moving snapshot**, and the real run, under the
   lock, may move a different set.
7. **The lock is held while the prompt waits.** A server started meanwhile exits, and its restart
   policy retries until the operator answers.
8. **The provenance label can be borrowed.** A host that admits colon subjects lets its identity
   provider issue `restactd:reown`, whose own writes would then read as an offline move. Such an
   operator can reserve the prefix with `RESTACT_RESERVED_SUBJECT_PREFIXES=restactd:`. Provenance
   decides nothing, so the cost is a misleading display.

## Testing

Tests come first. Engine cells go in a new `host/src/reown_tests.rs`, command cells in a new
`host/tests/cli_reown_392.rs` that drives the built binary on its own port block (the audit tests
hold 9318 to 9320). PostgreSQL cells are named `pg_*`, fail under `RESTACT_TEST_REQUIRE_PG=1`, and
join the CI PostgreSQL leg's filter. Seeding uses a real host with HS256 auth, and every host-side
step runs under both executor backends.

- Engine: the selection table moved from the handler tests; `run` with a recording verb mover
  (order, the slot skip, dry-run counts, `on_item` only after a commit); `move_object_owner` skips
  an object whose owner changed under the lock; each `reown_verb_record` outcome; a store failing
  on its nth write stops the run with the counts done and the audit text `(stopped part-way)`.
- Refusals: each ADR-0111 D3 refusal gives `400` on HTTP and exit 2 here with the same reason; a
  missing `--path`, no `--yes` off a terminal, no store, a URL on a build without PostgreSQL and a
  directory that is not a store root each exit 2 and leave the directory byte-identical.
- Lock and marker: with a server running the command exits 6, and the server keeps answering
  `/healthz` with its store unchanged; another command's lock exits 6; a filesystem that cannot
  lock exits 3 (the probe seam `checkpoint`'s tests use); a restore marker exits 1, before the lock
  and, through the seam, under it.
- Filesystem move: seed a `runs_as=owner` verb with the invoker grant, an `onCreate` hook, objects
  of `from`'s and of others', and a slot under the mount; run the command; start a host on the
  store. Owners moved; `runs_as`, the invoker grant and `boundVia` cleared; the hook paused, so a
  create under it logs `not fired: paused by an operator reown`; `deployedBy` and history length
  unchanged; others' objects and the slot untouched; moved objects' provenance names
  `restactd:reown`.
- Dry run, retry and typo: a dry run leaves the store byte-identical outside `locks/`, runs beside
  a live server, and prints what the real run prints apart from `dry-run=`. A second run and a
  misspelled `from` exit 0 with zero counts and the nothing-matched note.
- Parity, byte for byte: checkpoint one seeded store into two copies, run `POST /admin/reown` on a
  host over one and `restactd reown --json` on the other, compare the bodies byte for byte, then
  the stores apart from provenance `at` and `subject`. The matrix: `subtree` both ways, `ws/acme0`
  beside `ws/acme`, a pattern route, an instance shadow record, a definition selected through its
  D6 anchor, `from: anonymous` with ownerless objects, and other owners' items under the path.
- Output: a path with a percent-decoded newline (the `adr0111_reown_log_lines.rs` technique) prints
  as one escaped token and cannot forge a `done` line; no line contains the database password; the
  print-site allowlist test expects the new sites.
- Secrets: a half-configured pair exits 2; a full pair skips and counts the slot; neither variable
  and no `--no-secrets` exits 2 before opening the store, a dry run included, with the store
  byte-identical and the message naming both variables; `--no-secrets` beside a set variable exits
  2 naming it; `--no-secrets` alone runs and the stderr line says it declared no mount.
- PostgreSQL: the move and the parity cell; a live node converges (a bounded wait for `paused` in
  the verb's `meta`, then a create that does not fire the hook); a fake future row in
  `_sqlx_migrations` exits 2 with nothing changed; `sslmode=disable` without the opt-out exits 2;
  an unreachable database exits 1.
- After restact#391: a move of N objects moves N from `from`'s count to `to`'s on both stores, is
  never refused by `to`'s cap, a dry run moves nothing, and both doors move the same counts.

## Implementation plan

Each task starts with test-engineer's failing tests and ends with code-reviewer.

1. Chris accepts this ADR, including D4's PostgreSQL posture and D8's busy code.
2. Engine extraction (host-engineer): `host/src/reown.rs`, a slimmer `admin_reown.rs` and
   `WasmtimeExecutor::reown`; no observable change. Gate: the handler tests, the log-line test,
   `object-binding-test.sh` and conformance, on both backends.
3. The command on the filesystem store (host-engineer): `Cmd::Reown`, `host/src/cli/reown.rs`, the
   shared store-target helper, the print allowlist. Blocked by task 2.
4. The command on PostgreSQL (host-engineer): the worker connection, the schema check, the
   notifying verb mover, the CI filter. Blocked by task 3.
5. The restact#391 follow-on cells. Blocked by task 2 and restact#391.
6. Documentation (docs-keeper), at the program's close.

## References

- [restact#392](https://github.com/stackumi/restactd/issues/392), restact#391, restact#292.
- ADR-0050 (PostgreSQL peers), ADR-0100 (print sites), ADR-0108 D11 (the per-verb critical
  section), ADR-0111, ADR-0118 D6 and D11, ADR-0121 (external subjects), ADR-0124, ADR-0125 D1 and
  D4, ADR-0129.
- `host/src/admin_reown.rs`, `host/src/wasm_exec/manage.rs` (`reown`), `host/src/management.rs`
  (`with_verb_key`), `host/src/datadir_lock.rs`, `host/src/cli/checkpoint.rs`,
  `host/src/secrets.rs` (`decide`, `mount_matches`), `host/src/pg/mod.rs` (`connect_worker`).

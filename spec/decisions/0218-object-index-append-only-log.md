---
status: accepted
amends: [28, 48, 77, 125, 184]
summary: >-
  The filesystem store's object index is `objects.log`, a header then one checksummed record per change. A create or
  delete appends and syncs one line, and readers apply only new lines. A server folds a log that deletes dominate or
  creates have outgrown. A bad last line is dropped with a warning; other damage refuses. Store format
  `restact-fsstore/3`, no migration.
---
# ADR-0218 — The filesystem store's object index is an append-only log (restactd#2357)

**Status.** Accepted 2026-12-22 (approved by Nathan Byrd, 2026-12-22) ·
**Date:** 2026-12-22 ·
**Amends:** ADR-0028 (the `FsStore` index), ADR-0048 (items 1 and 6: the copied artifacts, the stamp), ADR-0077
(item 2), ADR-0125 (D2 and D3: the live copy, the artifact list), ADR-0184 (D3 and D5) · **Feature token:** none ·
**Driven by:** restactd#2357. No `wit/`, x-restact schema, draft or registry change, and no HTTP status change.

Where another ADR says `objects.json`, read `objects.log`; where one names the store format `restact-fsstore/2`, read
`restact-fsstore/3`.

## Context

`FsStore` kept the object path index in one JSON file. Every create and delete read and rewrote all of it under one
lock, so each grew slower as the store grew. The goal is a create or delete cost that does not depend on the number of
stored objects, with no weaker crash, batch and damage guarantees. No existing data directory has to be kept: the first
release has not happened.

## Decisions

- **D1. Format.** `store/objects.log`. Each line is eight hex digits of CRC-32, a space, JSON and a newline. The first
  line is a header: the format name `restact-objects/1`, a random epoch, and `base`, the number of bytes after the
  header that were written together with it. Every other line is one record, `{"add":[paths],"del":[paths]}`. An empty
  list is left out. No record is empty, and none names a path in both lists.
- **D2. One record per change.** A create, a delete or a whole batch appends one record, adds and deletes together.
  Only paths that change the set are named; a change that adds and removes nothing appends nothing. A file that does
  not exist yet is written whole, by temp file and rename.
- **D3. Writing.** Under the exclusive index lock the writer catches up, cuts off an unfinished last line, writes the
  line in one write and syncs it. A failed write or sync cuts the file back. If that fails too, the append is in doubt
  (D8). The order against the state file, the owner counts and the blob references does not change. A second write of
  the owner counts is skipped when no owner's count falls.
- **D4. Epoch and base.** A new file has a new epoch, so a reader of the old one reloads. Nothing inside `base` can be
  an unfinished append, so damage there always refuses. A file shorter than its header and base is damage.
- **D5. Catch-up by position.** A process keeps one set and the position it has read or appended to. It reads only what
  follows. Before that it checks the header's epoch and re-reads the last appended line it applied, against its SHA-256: a line
  that was cut back can be replaced by another of the same length. A changed epoch or line, or a shorter or missing
  file, means reading the whole file again. A reader never reads past the length it saw before it started.
- **D6. The generation stamp.** ADR-0077's stamp still decides when a listing looks at the disk: this process's
  appends (failed ones too), wipes and the reap of an isolation worker move it. A write always catches up under the
  exclusive lock. A repeat write of a listed row whose state file exists takes only the shared lock and appends nothing.
- **D7. What is dropped and what refuses.** A last line that is unfinished or fails its checksum, past `base`, is left
  out, and the server warns. The next write cuts it off. Any other fault refuses: a bad earlier line, a bad header, a
  line with a right checksum that is not a record, or a whole record followed by more bytes on its line. A reader
  without the lock that seems to find damage reads again under the shared lock before refusing. A refused file is not
  rewritten. A server refuses to start on it; an isolation worker warns and refuses the requests that need the index.
- **D8. An append in doubt** in a batch makes the batch torn (ADR-0184 D5), even when every row was put back. If the
  batch deleted rows, the server logs an error naming them.
- **D9. Folding.** A fold is due when the file is longer than the smaller of two lengths: twice the size of its live
  entries plus 1 MiB, which catches deletes, and the end of its base plus the base again plus 1 MiB, which catches
  creates. It rewrites the file with only the live paths, at most 1,000 per line, under a new epoch, by temp file and
  rename. The fold runs after a create, delete, batch or listing read, takes the index lock only if it is free, and
  catches up under it first. A failure is a warning, and no path tries again until the file is 1 MiB longer than it
  was at the failure; a fold that lands and a wipe clear that wait. Only a
  server's store asks to fold (`FsStore::with_folding`). Isolation workers and commands such as `restactd audit`
  never do, because they can run beside a live server. Under process isolation the workers do the writing, so the
  server also checks when it reaps one (`Store::fold_if_due`): one `stat` while nothing is due, against the threshold
  it last read, so deletes made by workers are noticed later.
- **D10. Checkpoint.** A live checkpoint copies `objects.log` under the shared index lock, so the copy cannot join two
  versions of a replaced line.
- **D11. Store format.** The stamp is `restact-fsstore/3`. An older data directory is refused with the existing
  message. Nothing migrates it and `objects.json` is never read.

## Alternatives considered

- **An embedded database** (SQLite or redb). It could also remove the index load in each worker, but it is a much larger
  change and a new dependency inside the worker sandbox.
- **Keep the JSON file and only drop the redundant counts write.** Small, but it gains little and the cost still grows
  with the store.
- **Fold only when deletes dominate.** Creates alone then leave one line for each path, which at 100,000 objects loaded
  more slowly than the JSON file.
- **Read the JSON file or convert it.** There are no existing hosts to support.
- **Chain the line checksums.** It would catch the one case D5 misses (two appends undone within one read), and it
  would make the format and every test file more complex.

## Consequences

- A create or delete writes one line, whatever the number of stored objects. Creates still run one at a time.
- Creates cause a fold too, each time what was appended outgrows the base plus 1 MiB, so the file stays near twice its
  base plus 1 MiB at most while folds succeed. Under process isolation the call whose worker exits past the threshold
  pays for the fold.
- The set is kept in chunks of at most 1,024 paths. A write that overlaps a listing copies only the list of chunks and the
  chunks it changes.
- A process holds one set of paths, and loading it grows with the store. An isolation worker loads it before the verb
  starts, except for an uploaded verb that can use neither objects, nor other verbs, nor a model.
- A fold runs inside the request that triggers it and holds the index lock: median 30 ms at 100,000 objects and 243 ms
  at 1,000,000.
- A damaged or unfinished last line is dropped with a warning. A zeroed tail over several lines has no newline left in
  it, so it goes as one line. A change that was acknowledged is lost only if the disk damaged it afterwards.
- A `DELETE` removes the object's stored properties at once, and a binary value's bytes once nothing else holds them
  (ADR-0151). Its path stays readable in `objects.log` until the next rewrite, and in any snapshot copied before that;
  a log that stays under the fold threshold (on a small store, about 1 MiB of appended lines) is not rewritten.

## Measurements

Measured 2026-12-23: branch `e0564081a` against main `0528789ba`, on an Intel i7-8665U (4 cores, 8 threads, 23 GiB RAM)
with `/home` on btrfs (zstd:1), shared with other sessions. At 100,000 objects, the median of six paired runs' p50 (four
pairs at 1,000,000):

| Measure | Before | After |
|---|---|---|
| Create | 87.9 ms | 17.0 ms |
| Delete | 165.7 ms | 10.0 ms |
| Update | 9.8 ms | 8.3 ms |
| Listing, page size 1000 | 16.1 ms | 15.3 ms |
| `store_index` (worker index load) | 37.6 ms | 30.8 ms |
| Whole isolated call | 64.6 ms | 55.9 ms |
| `store_index`, 1,000,000 objects | 474 ms | 280 ms |
| Whole isolated call, 1,000,000 objects | 568 ms | 354 ms |

- Across the pairs at 100,000, create ran 60 to 90 ms before and 5.8 to 26 ms after; delete ran 156 to 196 ms before
  and 3.6 to 10.7 ms after.
- On an empty store the absolute times are inconclusive: the disk moved between a fast and a slow band, for updates
  too, whose code did not change. The ratio to an update in the same run is the usable figure: a create was 3.6 to 4.0
  times an update before and 1.6 to 2.5 times after.
- The index was seeded at the worst that creates alone leave. After many deletes the rule allows a larger file, which
  was not measured.
- In one of the six pairs at 100,000 the new version loaded the index more slowly (42.8 against 35.8 ms).
- The isolated call that pays for a fold took 68 to 86 ms, against about 43 ms for the calls before it and 33 ms for
  those after it. These are single sequential calls, not comparable with the table.

## Channel reach

- HTTP: no change to statuses or discovery.
- Operators: a new file name and store format. Docs: `docs/operate/storage.md`, `docs/operate/performance.md`,
  `docs/operate/troubleshooting.md`, `docs/project/stability.md`, `docs/architecture.md`,
  `docs/architecture/subsystems/executor-backends.md`, `host/CLAUDE.md`.
- The `restact` client, the `restact mcp` bridge and the plugin cheat-sheets need no change.

## Residual risk

- A running server does not notice damage in lines it has already read or written. Creates it acknowledges after that
  are in a file the next start refuses. The JSON file was read whole on every create, so this is weaker than before.
- A file cut at a line boundary past `base` cannot be noticed. Lines are not chained, so two appends undone within one
  read can leave a stale entry in memory until the next reload.
- An append in doubt can leave a stored row unlisted until its next write, and a delete of its governing anchor would
  miss it.
- A row can stay unlisted if another process deletes it and recreates it and that recreate's append fails: a repeat
  write in a process whose set still lists it appends nothing.

## References

`host/src/object_log.rs`, `host/src/store.rs` (`IndexView` to `index_lock_shared`, `fold_index`, `batch_ops`),
`host/src/tests/fs_object_log_tests.rs`, ADR-0028, ADR-0048, ADR-0077, ADR-0184, restactd#2357.

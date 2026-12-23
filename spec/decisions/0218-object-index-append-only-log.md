---
status: accepted
amends: [28, 77, 184]
summary: >-
  The filesystem store's object index is `objects.log`, a header then one checksummed record per change. A create or
  delete appends and syncs one line, and readers apply only new lines. A server folds a log that deletes dominate or
  creates have outgrown. A bad last line is dropped with a warning; other damage refuses. Store format
  `restact-fsstore/3`, no migration.
---
# ADR-0218 — The filesystem store's object index is an append-only log (restactd#2357)

**Status.** Accepted 2026-12-22 (approved by Nathan Byrd, 2026-12-22) · **Date:** 2026-12-22 ·
**Amends:** ADR-0028 (the `FsStore` index), ADR-0077 (amendment 2), ADR-0184 (D3 and D5) · **Feature token:** none ·
**Driven by:** restactd#2357. No `wit/`, x-restact schema, draft or registry change, and no HTTP status change.

Where an earlier record says `objects.json`, the index it means is now `objects.log`. Where one names the store
format `restact-fsstore/2`, the format is now `restact-fsstore/3`.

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
- **D5. Catch-up by position.** A process keeps one set and the position it has read to. It reads only what follows.
  Before that it checks the header's epoch and re-reads the last appended line it applied, against its SHA-256: a line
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
- **Read the JSON file or convert it.** There are no existing hosts to support.
- **Chain the line checksums.** It would catch the one case D5 misses (two appends undone within one read), and it
  would make the format and every test file more complex.

## Consequences

- A create or delete writes one line, whatever the number of stored objects. Creates still run one at a time.
- A listing that overlaps a create makes that create copy the set once.
- A process holds one set of paths, and loading it still grows with the store, in every isolation worker too.
- A fold runs inside the request that triggers it and holds the index lock: median 30 ms at 100,000 objects and 243 ms
  at 1,000,000.
- A damaged or unfinished last line is dropped with a warning. A zeroed tail over several lines has no newline left in
  it, so it goes as one line. A change that was acknowledged is lost only if the disk damaged it afterwards.

## Measurements

> **TO BE ADDED:** create, delete, update, listing and worker index load times, before and after.

## Channel reach

- HTTP: no change to statuses or discovery.
- Operators: a new file name and store format. Docs: `docs/operate/storage.md`, `docs/operate/performance.md`,
  `docs/operate/troubleshooting.md`, `docs/project/stability.md`, `docs/architecture.md`,
  `docs/architecture/subsystems/executor-backends.md`, `host/CLAUDE.md`.
- The `restact` client, the `restact mcp` bridge and the plugin cheat-sheets need no change.

## Residual risk

- A running server does not notice damage in lines it has already read. Creates it acknowledges after that are in a
  file the next start refuses. The JSON file was read whole on every create, so this is weaker than before.
- A file cut at a line boundary past `base` cannot be noticed. Lines are not chained, so two appends undone within one
  read can leave a stale entry in memory until the next reload.
- An append in doubt can leave a stored row unlisted until its next write, and a delete of its governing anchor would
  miss it.
- A row can stay unlisted if another process deletes it and recreates it and that recreate's append fails: a repeat
  write in a process whose set still lists it appends nothing.

## References

`host/src/object_log.rs`, `host/src/store.rs` (`IndexView` to `index_lock_shared`, `fold_index`, `batch_ops`),
`host/src/tests/fs_object_log_tests.rs`, ADR-0028, ADR-0048, ADR-0077, ADR-0184, restactd#2357.

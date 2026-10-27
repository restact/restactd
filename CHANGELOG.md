# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added

- `restactd checkpoint [--out DIR] [--token-stdin] [--timeout D] [--json]` writes a verified snapshot of the filesystem store, offline under the data-directory lock or through `POST /admin/checkpoint` on a running server, and `restactd restore --from DIR [--json]` replaces a stopped host's store with a snapshot, keeping the previous state in `pre-restore-<time>/`. A live snapshot is copied index files first, then `state/`, then `blobs/`, so it never names a blob it lacks, and a FIFO, socket, device or symlink inside the store is refused. A snapshot is written into a `.partial-` directory and takes its name once whole. The live path sends to one IP-literal `RESTACT_BIND` address, and only while the lock file reads `server`. An interrupted restore is rolled back from its `{ts, from}` marker without deleting an original (#522).
- A filesystem host takes an exclusive lock on `<data-dir>/locks/data-dir.lock` and refuses to start when another process holds the directory. A directory with a `RESTORE-IN-PROGRESS.json` marker also refuses to start.
- `restactd healthcheck [--ready] [--timeout D]` probes `/healthz` or `/readyz` on the `RESTACT_BIND` address. The container `HEALTHCHECK` uses it and the runtime image no longer installs `curl`.
- `restactd token mint --sub S [--role R] [--group G] [--scope S] [--claim K=V] [--ttl D] [--json]` signs an HS256 bearer token with the `RESTACT_JWT_SECRET` in the environment.
- Script verbs: Python gains `llm.complete`, and both script tiers read stored binary values with `obj.getBytes()`/`obj.get_bytes()` (capped at 6 MiB, ADR-0126); a JavaScript verb can return a `Uint8Array` or `ArrayBuffer` as the response bytes (#558, #559, #561).
- Editor types for script verbs: `sdk/js/restact.d.ts` and `sdk/python/restact.pyi`, checked against `wit/` and the runners by `make check-verb-types` (#483).
- The `restact` command line: a skeleton with `context add|use|ls|rm|show` and `discover`, exit codes by failure class, `--json` output, and a config and credentials file that refuses unsafe permissions. The HTTP client core it shares with the MCP bridge now lives in the `restact` library crate (#486).
- `restact deploy`, `call`, `ls verbs|objects`, `get`, `put` and `rm`: deploy a JavaScript, Python or Wasm verb, call a verb with the method taken from discovery, list and read and write objects, and remove objects or verbs. Uploads and listings stay within `--max-bytes`, binary output is not written to a terminal without `-o`, and `rm` asks for confirmation only when stdin and stderr are terminals, so a script must pass `--yes` (#486).
- `restact history` and `rollback` (a row number or a hash prefix, sent with `If-Match` from the code tag), `restact events tail` (reconnects with `Last-Event-ID`, an idle timeout, Ctrl-C exits 130, `--json` prints one event per line), and `restact admin reset|checkpoint|reown` (#486).

### Changed

- `POST /admin/reset` and every checkpoint share one admin-operation lock: one that finds the other running is refused `409` (`conflict`) instead of a reset deleting blobs under a live copy, an interval tick that finds the lock held is skipped, `POST /admin/checkpoint` is exempt from `RESTACT_REQUEST_TIMEOUT_MS`, a checkpoint's copy finishes even when its client gives up, and shutdown waits for a running copy (#551).
- A `RESTACT_ISOLATION` value other than `process`, an empty one included, refuses to start (exit 1); only an unset variable runs in-process (#568).
- `RESTACT_ISOLATION=process` with neither `RESTACT_DATA_DIR` nor `RESTACT_DATABASE_URL` refuses to start (exit 1), with one line naming all three variables (#568).
- A `RESTACT_BIND` host name that resolves to more than one address, such as `localhost` on a dual-stack machine, refuses to start (exit 1) and asks for an IP literal; a name with one address and every IP literal bind as before (#555).
- Requests to an `http://` server no longer go through `HTTP_PROXY`, `http_proxy`, `ALL_PROXY` or `all_proxy`, for both the `restact` command and the MCP bridge, so a proxy never sees the bearer token in the clear. An `https://` server keeps the proxy settings.
- `PUT` with `If-None-Match: *` is a create-only write on objects (JSON, binary and the secrets mount), atomic under the object lock: an existing object returns `412` (#182). `If-Match` and `If-None-Match` on the data plane share one parser (`400` when malformed, repeated lines combined), apply to `GET`, `PUT` and `DELETE`, and are evaluated after the authority check, so a caller who may not write or delete gets `403`, never `412` or `400`. A `GET` or `DELETE` precondition on an absent object is the plain `404`, the secrets mount refuses an unsupported or malformed precondition on `PUT` and `DELETE` only after the authority check and leaves the secret in place, a coupled-mode `DELETE` checks bound-verb authority before the precondition, and `If-Match: *` means a current representation exists, so a write-only caller can use it. Every `405` carries an `Allow` header matching `OPTIONS` for the path, and a method on an undeployed verb is `404` (#245).

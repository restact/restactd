# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added

- A filesystem host takes an exclusive lock on `<data-dir>/locks/data-dir.lock` and refuses to start when another process holds the directory. A directory with a `RESTORE-IN-PROGRESS.json` marker also refuses to start.
- `restactd healthcheck [--ready] [--timeout D]` probes `/healthz` or `/readyz` on the `RESTACT_BIND` address. The container `HEALTHCHECK` uses it and the runtime image no longer installs `curl`.
- `restactd token mint --sub S [--role R] [--group G] [--scope S] [--claim K=V] [--ttl D] [--json]` signs an HS256 bearer token with the `RESTACT_JWT_SECRET` in the environment.
- Script verbs: Python gains `llm.complete`, and both script tiers read stored binary values with `obj.getBytes()`/`obj.get_bytes()` (capped at 6 MiB, ADR-0126); a JavaScript verb can return a `Uint8Array` or `ArrayBuffer` as the response bytes (#558, #559, #561).
- Editor types for script verbs: `sdk/js/restact.d.ts` and `sdk/python/restact.pyi`, checked against `wit/` and the runners by `make check-verb-types` (#483).

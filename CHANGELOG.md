# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

- `PUT` with `If-None-Match: *` is a create-only write on objects (JSON, binary and the secrets mount), atomic under the object lock: an existing object returns `412` (#182). `If-Match` and `If-None-Match` on the data plane share one parser (`400` when malformed, repeated lines combined), apply to `GET`, `PUT` and `DELETE`, and are evaluated after the authority check, so a caller who may not write or delete gets `403`, never `412` or `400`. A `GET` or `DELETE` precondition on an absent object is the plain `404`, the secrets mount refuses an unsupported or malformed precondition on `PUT` and `DELETE` only after the authority check and leaves the secret in place, a coupled-mode `DELETE` checks bound-verb authority before the precondition, and `If-Match: *` means a current representation exists, so a write-only caller can use it. Every `405` carries an `Allow` header matching `OPTIONS` for the path, and a method on an undeployed verb is `404` (#245).
- Script verbs: Python gains `llm.complete`, and both script tiers read stored binary values with `obj.getBytes()`/`obj.get_bytes()` (capped at 6 MiB, ADR-0126); a JavaScript verb can return a `Uint8Array` or `ArrayBuffer` as the response bytes (#558, #559, #561).
- Editor types for script verbs: `sdk/js/restact.d.ts` and `sdk/python/restact.pyi`, checked against `wit/` and the runners by `make check-verb-types` (#483).

# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

- Script verbs: Python gains `llm.complete`, and both script tiers read stored binary values with `obj.getBytes()`/`obj.get_bytes()` (capped at 6 MiB, ADR-0126); a JavaScript verb can return a `Uint8Array` or `ArrayBuffer` as the response bytes (#558, #559, #561).
- Editor types for script verbs: `sdk/js/restact.d.ts` and `sdk/python/restact.pyi`, checked against `wit/` and the runners by `make check-verb-types` (#483).

# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

- The `restact` command line: a skeleton with `context add|use|ls|rm|show` and `discover`, exit codes by failure class, `--json` output, and a config and credentials file that refuses unsafe permissions. The HTTP client core it shares with the MCP bridge now lives in the `restact` library crate (#486).
- Requests to an `http://` server no longer go through `HTTP_PROXY`, `http_proxy`, `ALL_PROXY` or `all_proxy`, for both the `restact` command and the MCP bridge, so a proxy never sees the bearer token in the clear. An `https://` server keeps the proxy settings (#588).
- Script verbs: Python gains `llm.complete`, and both script tiers read stored binary values with `obj.getBytes()`/`obj.get_bytes()` (capped at 6 MiB, ADR-0126); a JavaScript verb can return a `Uint8Array` or `ArrayBuffer` as the response bytes (#558, #559, #561).
- Editor types for script verbs: `sdk/js/restact.d.ts` and `sdk/python/restact.pyi`, checked against `wit/` and the runners by `make check-verb-types` (#483).

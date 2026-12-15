# Discovery and optional features

A client asks the server what it supports instead of assuming. The answer is a JSON document at `/.well-known/restact`, and a generated OpenAPI description at `/openapi.json`.

```sh
curl localhost:8080/.well-known/restact
```

The response has two top-level members: `service`, the server's configuration, and `verbs`, the deployed verbs visible to the caller (those it may read, run or own) with their route and descriptor.

```json
{
  "service": {
    "version": "…",
    "consistency": "conditional",
    "objectBinding": "implicit",
    "accessorDispatch": true,
    "lifecycleHooks": true,
    "openapi": "/openapi.json",
    "features": ["data-plane", "composition", "…"],
    "acceptedSourceLanguages": ["application/wasm", "…"],
    "defaultCapabilities": { "world": "plugin", "networkAccess": "none", "…": "…" }
  },
  "verbs": [ { "route": "…", "verb": { "…": "…" } } ]
}
```

This is trimmed; the real document carries more members. Some, such as `delegation` and `subTokenTtl`, appear only when their feature is on. See the [HTTP API](../http-api.md#discovery) for the full shape.

## The base URL

The URL a client is given is a base URL: a scheme, an authority and, for a server mounted under a path, a prefix, as in `https://h.example/restact`. restactd has no prefix. A client appends every path to the base as text, so discovery is at `<base>/.well-known/restact`, and it does not derive the base from another URL or ask the origin's root. A `Location` (the one on a `202` too), `service.openapi`, `$links` or `$verbs` value is a reference: resolve it against the URL of the request that returned it. Object paths and routes (a discovery `route`, a `$name`, an event topic) never carry the prefix.

## What `service` tells you

| Field | Meaning |
|---|---|
| `features` | Tokens naming each optional capability the server implements. |
| `consistency` | The guarantee for object writes: `conditional` (per-object, with `ETag` and `If-Match`) or `atomic-invocation` (a verb's whole write set commits or none of it does). |
| `objectBinding` | How deploying a verb relates to its object: `implicit` or `strict`. |
| `accessorDispatch`, `lifecycleHooks` | Whether accessor verbs and lifecycle hooks are active. |
| `acceptedSourceLanguages` | The source media types an upload may name, in `?lang=` on `POST /v1/modules`: always `application/wasm`, plus `text/javascript` and `text/x-python` when their runner is loaded. |
| `defaultCapabilities` | The baseline world and limits for a verb. |

Each entry in `verbs` has the `route`, and a `verb` descriptor with its `name`, `kind` (function or action), `binding`, `sourceMediaType`, `callGraph` and `capabilities`. The `capabilities` object holds the world, the imported interfaces, the declared limits (`maxComputeUnits`, `maxDurationSeconds`, `maxMemoryBytes`) and `networkAccess`. A verb the server provides itself, such as one an embedding application registers, is exempt from the memory and compute limits, so its `capabilities` carry `maxDurationSeconds` and omit the other two. `defaultCapabilities` describes the verbs deployed to the server and keeps all three. `produces` and `runsAs` appear when the verb sets them. Owner-sensitive fields are left out of the descriptor.

## Optional features

The protocol has a small mandatory core. Everything else is optional and advertised as a token in `features`. Examples are `object-listing` for `GET /v1`, `verb-object-query` for the paged `query` call, `object-self-path` for a verb reading its own object's path, `caller-groups`, `compose-patterns`, `runs-as-owner`, `lifecycle-hooks`, `mediated-egress` and `llm-connector`. Some tokens depend on configuration: `mcp-facet` appears only when `/mcp` is mounted, and `mediated-egress` and `llm-connector` only when an operator has configured the outbound allowlist. The reference of tokens is [Feature flags in discovery](../reference/features.md).

Two rules follow:

- A client checks for a token before using the feature, and falls back or stops when it is absent.
- A verb that needs a feature the server does not offer is refused. A component that imports an interface the server lacks cannot be deployed, and a request for an unsupported optional behaviour returns `501`.

The conformance suite relies on the same mechanism. It reads the discovery document and runs only the checks whose features are advertised, so one suite validates a minimal server and a full one. See [Conformance suite](../reference/conformance.md).

## OpenAPI

`GET /openapi.json` returns an OpenAPI 3.1 document of the live surface: every verb route the caller may read or invoke as a path, with the REST:ACT descriptor attached under `x-restact`. It is built from the same source and filtered the same way as discovery, so it reveals nothing the discovery document does not show that caller. Its strong `ETag` is a hash of the filtered body, so a tag from one caller's view never matches another's. It honours `If-None-Match`. The server always serves it, and `service.openapi` points to it.

An operator can set `RESTACT_OPENAPI_SPEC` to a hand-written OpenAPI 3.1 file. The server then merges that document with the live parts on each request: verb descriptors always stay current, and the operator's own operation objects and data-plane documentation pass through. See [Configuration](../configuration.md).

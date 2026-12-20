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
  "verbs": [ { "route": "library:shortlist", "ownedByCaller": false, "verb": { "…": "…" } } ]
}
```

The example omits some fields. See the [HTTP API](../http-api.md#discovery) for the full shape.

## The base URL

The URL a client is given is a base URL: a scheme, an authority and, for a server mounted under a path, a prefix, as in `https://h.example/restact`. restactd has no prefix. A client appends every path to the base as text, so discovery is at `<base>/.well-known/restact`, and it does not derive the base from another URL or ask the origin's root. A `Location` (the one on a `202` too), `service.openapi`, `$links` or `$verbs` value is a reference: resolve it against the URL of the request that returned it. Object paths and routes (a discovery `route`, a `$name`, an event topic) never carry the prefix.

## What `service` tells you

| Field | Meaning |
|---|---|
| `features` | Tokens naming each optional capability the server implements. |
| `consistency` | The guarantee for object writes: `conditional` (per-object, with `ETag` and `If-Match`) or `atomic-invocation` (a verb's whole write set commits or none of it does). |
| `objectBinding` | How deploying a verb relates to its object: `implicit` or `strict`. |
| `accessorDispatch`, `lifecycleHooks` | Whether accessor verbs and lifecycle hooks are active. |
| `acceptedSourceLanguages` | The source media types an upload may name, in `?lang=` on `POST /act/modules`: always `application/wasm`, plus `text/javascript` and `text/x-python` when their runner is loaded. |
| `defaultCapabilities` | The baseline world and limits for a verb. |
| `httpVerbs` | With `verb-http-handler`, `requestHeaders` lists the fields an HTTP verb may declare. With `verb-http-query` (always with `verb-http-handler`), an HTTP verb's `httpVerb.requestQuery` lists the query parameters it declared, then `*` when it accepts and drops the rest. With `webhook-verification`, `webhookSchemes` lists the supported signature schemes. |
| `subTokenTtl` | With `path-scoped-tokens`, the default and maximum lifetime in seconds for a read-only token. |
| `delegation` | With `delegated-tokens`, `grantTtl` and `tokenTtl` give the default and maximum lifetimes. `revocationLatencySeconds` is zero because restactd checks each request. |

## What a verb entry tells you

Each entry has a `route`, an `ownedByCaller` flag and a `verb` descriptor. The flag is true when the caller owns the definition and last wrote its code, declarations and data-property declarations. It is always false for anonymous callers. It grants no permissions and says nothing about other verbs this one calls.

The descriptor identifies the verb by `name`, `kind`, `binding` and `sourceMediaType`. Check these fields before calling it.

- `callGraph` lists the declared calls with the kind recorded when the calling verb was saved. `requiresFeatures` lists any features it requires.
- `capabilities` gives the world, interfaces, `networkAccess` and limits. For scripts the interfaces reflect the grants made at deployment. Native verbs have a time limit (`maxDurationSeconds`). Uploaded verbs also have `maxComputeUnits` and `maxMemoryBytes`.
- `runsAs: "owner"` signals a change of authority. The `invoker` flag indicates a grant to read the original caller’s identifier. See [Identity and authority](identity-and-authority.md).
- When present, `inputSchema`, `outputSchema` and `produces` describe inputs and outputs. An HTTP verb’s `httpVerb` lists its own `requestHeaders`, `requestQuery`, response types and redirect policy. A verified webhook exposes only `verify.scheme` for verification.

Discovery omits each declared data property's default value and access lists.

## Optional features

Check the token for the operation you need in `service.features`. For example, `object-listing` covers `GET /act`, while `verb-object-query` lets a verb query objects. See [Feature flags in discovery](../reference/features.md) for the conditions behind each token.

If a feature is absent, choose a fallback or stop. The response depends on what you ask for.

- A missing feature explicitly declared with `requires=` gives `501 unsupported-feature` at deployment. If it becomes unavailable later, the host refuses to run the verb.
- An upload in an unavailable scripting language gives `415`. A component that imports an interface the host does not offer gives `403 disallowed-import`.
- A disabled admin route such as `POST /admin/reset` gives `404`.

The conformance suite relies on the same mechanism. It reads the discovery document and runs only the checks whose features are advertised, so one suite validates a minimal server and a full one. See [Conformance suite](../reference/conformance.md).

## OpenAPI

`GET /openapi.json` returns an OpenAPI 3.1 document of the live surface: every verb route the caller may read or invoke as a path, with the REST:ACT descriptor attached under `x-restact-verb`. It is built from the same source and filtered the same way as discovery, so it reveals nothing the discovery document does not show that caller. Its strong `ETag` is a hash of the filtered body. Callers with identical responses get the same tag. It honours `If-None-Match`. The server always serves it, and `service.openapi` points to it.

An operator can set `RESTACT_OPENAPI_SPEC` to a hand-written OpenAPI 3.1 file. The server then merges that document with the live parts on each request: verb descriptors always stay current, and the operator's own operation objects and data-plane documentation pass through. See [Configuration](../configuration.md).

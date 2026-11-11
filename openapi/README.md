# OpenAPI `x-restact` extension

The `x-restact-*` OpenAPI 3.1 extension for describing REST:ACT ACT verbs. It lets an ordinary
OpenAPI document carry the machine-readable verb declarations REST:ACT needs — kind
(function/action), binding, capability + resource envelope, declared call graph, consistency
requirement, and async support — aligned field-for-field with the `rest-act:plugin@0.1.0`
WIT contract and with [`draft-byrd-restact-protocol-00`](https://github.com/stackumi/restact/blob/main/draft-byrd-restact-protocol-00.md) and its four extension drafts (Objects, Events, Delegation, Connectors) and the Presentation draft.

## Artifacts

| File | What |
|---|---|
| [`x-restact-extension.schema.json`](x-restact-extension.schema.json) | The JSON Schema (Draft 2020-12, OpenAPI 3.1's dialect) for the extension. Canonical URL: `https://restact.dev/schema/openapi/x-restact/0.1.0.json` (domain provisional). |
| [`examples/docs.openapi.yaml`](examples/docs.openapi.yaml) | Annotated docs service: `:wordCount` (function), `:summarize` (action, async + composition), `:archive` (by `$ref`), unbound `:bulkImport`, and the operation resource. |
| [`examples/library.openapi.yaml`](examples/library.openapi.yaml) | A library service with a hand-written data plane. |
| [`examples/webhook.openapi.yaml`](examples/webhook.openapi.yaml) | A verified GitHub webhook receiver deployed as an HTTP-shaped verb (`httpVerb`, `service.httpVerbs`). |
| [`fixtures/http-verbs.openapi.yaml`](fixtures/http-verbs.openapi.yaml) | Every HTTP-verb member; `scripts/validate.py` derives its single-mutation refusal cases from it. |
| [`examples/netizen.openapi.yaml`](examples/netizen.openapi.yaml) | The profile-interaction demo: a `get` **accessor**, an `onEnter`/`onPoke` **lifecycle hook**, `plugin-compose` composition, and the three-party authority model. |
| [`scripts/validate.py`](scripts/validate.py) | Validates the schema against the 2020-12 meta-schema and checks every example against it. |

```sh
python3 openapi/scripts/validate.py        # requires pyyaml + jsonschema
```

## The three placements

- **`info.x-restact`** — service-wide config and the advertised optional-feature set / consistency
  level. This is the machine-readable source for the `/.well-known/restact` discovery document
  (draft §Discovery): `version`, `discovery`, `asyncStatusPath`, `consistency`, `features`,
  `defaultCapabilities`, `httpVerbs`.
- **Operation `x-restact-verb`** — one verb's declaration on the operation that invokes it. May be
  inline or `{ "$ref": "#/components/x-restact-verbs/<name>" }`. Fields: `name`, `role`
  (`application` | `accessor` | `lifecycle-hook`), `kind` (`function` | `action`), `binding`
  (`entity` | `collection` | `unbound`), `idempotent`, `async`
  (`unsupported` | `optional` | `required`), `capabilities`, `httpVerb`, `callGraph`, `consistency`,
  `requiresFeatures`, `properties`, `sourceMediaType`, `produces` (output media type the invocation
  response carries, e.g. `text/html`; ADR-0023). A verb that reads/writes object data declares the
  `rest-act:plugin/object` interface in `capabilities.interfaces` and targets a `plugin-object*` world.
- **`components.x-restact-verbs`** — a map of reusable verb definitions referenced from operations.

The extension also defines reusable response schemas: `asyncAccepted` (the `202` body, the operation
resource in its first state: `name`, `done`), `asyncOperation` (the AIP-151 pollable resource),
and `problem` (RFC 9457 + `restact_code` / `restact_verb`).

## Constraints the schema enforces

Beyond shape, the schema encodes spec rules as cross-field constraints (exercised by the negative
teeth-tests run during development):

- a **function** declares no `sideEffects` and its `callGraph` edges are all functions (a function
  must not invoke an action — draft §Composition rule 5);
- composition requires the **`plugin-compose`** world: a verb on the minimal `plugin` world has an
  empty `callGraph`;
- an **application** verb name is AIP-136 camelCase and never a reserved data-method name; an
  **accessor** name is one of `get`/`list`/`create`/`update`/`set`/`delete` (and `get`/`list` must
  be functions — Objects draft §Active Properties); a **lifecycle-hook** name begins with `on`.

Names in `capabilities.interfaces`, `properties`, and `sourceMediaType` draw on the IANA-style
registries in [`registries/`](https://github.com/stackumi/restact/tree/main/registries/).

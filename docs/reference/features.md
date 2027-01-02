# Feature flags in discovery

Check `service.features` on the host you intend to call. The list depends on the build,
loaded runners and operator settings. For example, a host with a scripting runner advertises
`source-languages`. Check `service.acceptedSourceLanguages` to see which scripts it accepts.

```sh
curl -fsS http://127.0.0.1:8080/.well-known/restact | jq '.service | {features, acceptedSourceLanguages}'
```

The tables show the defaults for restactd and what enables each optional feature.
Fields such as `consistency`, `objectBinding`, `accessorDispatch`, `lifecycleHooks` and
`openapi` describe the service separately. See [Discovery and optional features](../concepts/discovery.md)
for how clients use the list and the [REST:ACT specification](https://github.com/restact/restact)
for the feature registry.

## Verb deployment and management

| Token | What it enables | When it is on | Guide |
|---|---|---|---|
| `code-management` | Read, replace and delete a verb's code and properties over HTTP (`:verb/code`, `:verb/policy`, `:verb/props`). | **default** | [HTTP API](../http-api.md) |
| `verb-reference-deployment` | `POST /act/modules` creates or replaces a verb. | **default** | [HTTP API](../http-api.md) |
| `verb-private-default` | A new verb is owner-only until the deployer widens its policy. | **default** | [Authoring reference](../authoring-verbs.md) |
| `verb-conditional-requests` | `ETag` and `If-Match` on verb code, policy and property writes, and `If-None-Match: *` to create without replacing. | **default** | [HTTP API](../http-api.md) |
| `verb-conditional-deployment` | `If-Match` on `POST /act/modules`: a deploy replaces a verb only while its `deploymentTag`, from `…:verb/meta` or the last `201`, still matches. | **default** | [HTTP API](../http-api.md#deploy-a-verb) |
| `verb-http-handler` | A verb deployed with `http=true` sets its own status, `Location`, header fields and content type, and reads the request fields it declares. | **default** (`RESTACT_VERB_HTTP_HANDLERS=off` removes it) | [Authoring reference](../authoring-verbs.md#http-verbs-status-header-fields-and-redirects) |
| `verb-http-query` | An HTTP verb declares the query parameters it reads (`request_query`, `*` to accept and drop the rest) and reads them with `request.query` and `query-all`; `httpVerb.requestQuery` in discovery. Always advertised with `verb-http-handler`. The refusal of an undeclared name on a verb call or an object path is a rule of the core and has no token. | **default** (`RESTACT_VERB_HTTP_HANDLERS=off` removes it with `verb-http-handler`) | [Authoring reference](../authoring-verbs.md#http-verbs-status-header-fields-and-redirects) |
| `verb-relative-location` | An HTTP verb may set a relative reference as its `Location`; the host resolves it against the request URL and sends the resolved path. Needs `verb-http-handler`. | **default** with `verb-http-handler` | [Authoring reference](../authoring-verbs.md#shape-the-response) |
| `webhook-verification` | A verb deployed with `verify` answers only deliveries whose signature the host has checked; `service.httpVerbs.webhookSchemes` lists the schemes. Needs `verb-http-handler`, and a source of secrets: the server's own or an embedder's. | opt-in: needs `RESTACT_SECRETS_URL` (or an embedder's lookup) and a durable store (`RESTACT_DATA_DIR` or PostgreSQL); `RESTACT_WEBHOOK_VERIFICATION=off` removes it | [Receive signed webhooks](../guides/webhooks.md) |
| `host-api-root` | Every verb can read the path of the API root as a client reaches it (`host.api-root`), `/act` on this host, for the links it writes. | **always** | [Authoring reference](../authoring-verbs.md#link-to-an-object-or-a-verb) |
| `verb-history` | `GET :verb/history` and `POST :verb/rollback`: the deployment history of a verb and a rollback to an earlier version. | **default** | [HTTP API](../http-api.md) |
| `verb-schemas` | `POST /act/modules` takes `input_schema` and `output_schema` (JSON Schema 2020-12, at most 8 KiB each), carried as `inputSchema` and `outputSchema` in discovery and typing `/openapi.json` and the `restact mcp` tools. Advisory; never enforced. | **default** | [HTTP API](../http-api.md) |
| `verb-owned-by-caller` | Each discovery entry carries `ownedByCaller` beside `route` and `verb`: true when the caller owns the definition at that route and its current owner made the latest write of its code, of each declaration and of its data-property declarations, false otherwise and always for the anonymous caller. Advice, never enforced. | **default** | [HTTP API](../http-api.md) |
| `source-languages` | The host accepts source code alongside `application/wasm`. Check `service.acceptedSourceLanguages` for the available languages. | When the host has a JavaScript or Python runner registered. Release archives bundle both runners. | [Language tiers](../concepts/language-tiers.md) |
| `presentation-verbs` | A function verb with `produces=application/vnd.restact.ui+json` returns a declarative UI document. | **default** | [HTTP API](../http-api.md) |
| `openapi-document` | `service.openapi` points at `/openapi.json`, a generated OpenAPI 3.1 description of the live surface. | **default** | [HTTP API](../http-api.md) |

## Invocation

| Token | What it enables | When it is on | Guide |
|---|---|---|---|
| `composition` | A verb can call other verbs through the `compose` capability under a declared call graph and one shared budget. | **default** | [Compose verbs](../guides/composition.md) |
| `compose-patterns` | The call graph accepts `*:<verbName>` edges, which name a verb on any object. | **default** | [Compose verbs](../guides/composition.md) |
| `composition-limits` | A verb can limit the compute, the time or both of one call it makes (`compose.invoke-limited`). | **default** | [Limit one call](../guides/composition.md#limit-one-call) |
| `verb-not-deployed` | A route that resolves to no verb answers `404` with the code `verb-not-deployed`, and a verb that ran never passes that code on to its caller. | **default** | [HTTP API](../http-api.md) |
| `runs-as-owner` | With `runs_as=owner`, the host checks the caller's execute permission first, then runs the verb with the owner's subject alone. | **default** | [Identity and authority](../concepts/identity-and-authority.md) |
| `query-input` | A function reads its input from `?input=` as well as the request body. A core rule rather than an optional feature: every function path takes `?input=`, and the token is advertised on every host. | **always** | [HTTP API](../http-api.md) |
| `idempotency-key` | The host honours `Idempotency-Key` on an action: a repeat by the same authenticated caller on the same route replays the first result. An anonymous caller's key is ignored. | **always** | [HTTP API](../http-api.md#idempotency) |
| `async-operations` | An action can accept `Prefer: respond-async` and return `202` with a poll URL in `Location`. HTTP verbs ignore this preference. On hosts with authentication enabled, anonymous calls also run synchronously. | **default** | [HTTP API](../http-api.md) |
| `operations-listing` | `GET /operations` lists the caller's own operations. | **default** | [HTTP API](../http-api.md) |
| `conditional-requests` | `ETag`, `If-None-Match` and `If-Match` on the data plane. | **default** | [HTTP API](../http-api.md) |
| `invocation-compute-units` | An owner of the whole call tree or a direct operator can request its measured fuel. | Authentication configured | [HTTP API](../http-api.md#compute-per-call) |
| `invocation-write-scope` | A request can send `Restact-Write-Scope`, a list of object path prefixes or `none`; every write the call tree makes as the caller outside them is `403 forbidden`, and the host echoes the applied scope. | **default** | [HTTP API](../http-api.md#write-scope-invocation-write-scope) |
| `atomic-conditional` | A conditional write is checked inside the object's write lock, so at most one of two racing writers succeeds. | **default** | [HTTP API](../http-api.md) |

## Object data

| Token | What it enables | When it is on | Guide |
|---|---|---|---|
| `data-plane` | Object data is readable and writable as a noun: `GET`, `PUT` and `DELETE /act/<object>`. | **default** | [Store and query object data](../guides/object-data.md) |
| `data-properties` | An object can declare named properties with a scope, a `final` flag, access lists and a default. | **default** | [Store and query object data](../guides/object-data.md) |
| `object-data-access` | A verb can read and write the data of the object it is bound to through the `object` capability. | **default** | [Store and query object data](../guides/object-data.md) |
| `object-data-read` | A verb can read object data through the `object` capability: `get` and `get-at`. `get-many-at`, `path`, `get-bytes`, `get-bytes-at`, `query` and `query-select` come under their own tokens (`object-get-many`, `object-self-path`, `object-binary`, `verb-object-query`, `verb-object-query-select`). A verb that only reads requires this token. restactd always advertises it together with `object-data-access`, because it can always write. `object-get-many`, `object-self-path`, `object-binary` and `verb-object-query` are advertised only with it, `verb-object-query-select` only with `verb-object-query`, and `object-cas`, `object-update`, `object-remove`, `object-remove-if`, `object-delete`, `object-set-subject` and `object-binary-write` only with `object-data-access`. | **default** | [Store and query object data](../guides/object-data.md) |
| `object-get-many` | A verb can read several properties of one object in one call, with `get-many-at`. | **default** | [Store and query object data](../guides/object-data.md#read-several-properties-at-once) |
| `object-listing` | `GET /act` lists the objects you can read, ordered by path, with pagination. | **default** | [Store and query object data](../guides/object-data.md) |
| `object-query` | The listing accepts `filter=` and `readMask=`. | **default** | [Store and query object data](../guides/object-data.md) |
| `object-listing-prefix` | The listing accepts `prefix=`, a path prefix that ends in `/`. | **default** | [Store and query object data](../guides/object-data.md) |
| `verb-object-query` | A verb can read a whole ordered, filtered, cursor-paginated page of objects with `query`. | **default** | [Store and query object data](../guides/object-data.md) |
| `verb-object-query-select` | A verb can read the same page with only the properties it names, with `query-select`. | **default** | [Store and query object data](../guides/object-data.md#return-only-some-properties) |
| `object-cas` | A verb can write a property only if its current value matches, with `set-at-if`. | **default**; withdrawn when `RESTACT_CONSISTENCY=atomic-invocation` | [Store and query object data](../guides/object-data.md) |
| `object-update` | A verb can write a property only if the object exists, with `update-at`, and also only if a property matches, with `update-at-if` (refused where `object-cas` is withdrawn, and in an HTTP verb). | **default** | [Store and query object data](../guides/object-data.md#write-only-to-an-object-that-exists) |
| `object-self-path` | A verb can read the concrete path of the object it was invoked on with `path`. | **default** | [Store and query object data](../guides/object-data.md) |
| `object-remove` | A verb can remove a property with `remove` and `remove-at`, under the authority that sets it. | **default** | [Store and query object data](../guides/object-data.md) |
| `object-remove-if` | A verb can remove a property only if a property of the object matches, with `remove-at-if` (refused in an HTTP verb). | **default**; withdrawn when `RESTACT_CONSISTENCY=atomic-invocation` | [Store and query object data](../guides/object-data.md#remove-a-property) |
| `object-delete` | A verb can delete an object with `delete` and `delete-at`, under the authority of a data-plane `DELETE` by the principal it runs as; under strict binding it never removes a verb. | **default** | [Store and query object data](../guides/object-data.md#delete-an-object) |
| `object-set-subject` | A verb can store the real subject with `set-subject` and `set-subject-at`. On a pairwise host, calls outside the [owner's own chain](../authoring-verbs.md#reading-the-caller-identity) need `identity:disclose` on a non-delegated credential. | **default** | [Store and query object data](../guides/object-data.md#record-the-caller) |
| `typed-values` | A property value is any JSON value, not only a string: the data plane stores and returns numbers, booleans, arrays and objects as sent, and a verb reads and writes them typed. A host without the token refuses non-string members, refuses typed writes with `invalid-input` and returns only text. | **default** | [Store and query object data](../guides/object-data.md) |
| `put-null-removes` | A `null` member in a `PUT` body removes that property, under the authority that sets it. | **default** | [Store and query object data](../guides/object-data.md) |
| `object-binary` | A verb can read a stored binary value with `get-bytes` and `get-bytes-at`. | **default** | [Store and query object data](../guides/object-data.md) |
| `object-binary-write` | A compiled verb can write a stored binary value with `set-bytes` and `set-bytes-at`, with the same checks as a binary `PUT` by the principal the verb runs as. A verb of any tier can remove one with `remove-bytes` and `remove-bytes-at`. | **default** | [Store and query object data](../guides/object-data.md) |
| `binary-values` | A non-JSON `PUT` stores the body as a binary value, and `GET` returns the bytes with the stored content type. | **default** | [Store and query object data](../guides/object-data.md) |
| `object-binding` | The coupled binding mode (`strict`) is in effect: deploying a verb relates to its object's existence and `DELETE` cascades to every verb anchored at the object, but is refused while that would remove a verb that runs as its owner or has the invoker grant, or, with objects stored below, one with a data property that is `shared` or not readable by `public`. `objectBinding` reports the mode and is always present. | **only under** `strict`; the mode comes from `RESTACT_OBJECT_BINDING` (`strict` when authentication is on, otherwise `implicit`) | [Configuration](../configuration.md) |
| `delete-refuse-cascade` | `DELETE /act/<obj>?_cascade=refuse` is refused `409` `object-binding` while it would remove any verb, and removes nothing. It has no effect where a delete removes no verb (`implicit` binding). Check for this token before sending the parameter. | **default** | [HTTP API](../http-api.md#refusing-the-cascade-delete-refuse-cascade) |
| `object-provenance` | `GET /act/<object>?meta=provenance` reports who created and last updated the object. | **default** | [HTTP API](../http-api.md) |
| `active-properties` | Accessor verbs (`:get`, `:update`, `:create`, `:delete`) mediate access to an object's data. | **default**; off with `RESTACT_ACCESSOR_DISPATCH=off` | [Authoring reference](../authoring-verbs.md) |
| `bare-path-accessor-dispatch` | A request to a bare object path goes to the matching accessor verb instead of the stored data. | **default**; same switch | [Authoring reference](../authoring-verbs.md) |
| `set-list-accessors` | The accessor set also includes `:set` and `:list`. | **default**; same switch | [Authoring reference](../authoring-verbs.md) |

## Access control and identity

| Token | What it enables | When it is on | Guide |
|---|---|---|---|
| `object-policy` | An object carries a `$policy` record governing read, write, delete and publish. | **default** | [Identity and authority](../concepts/identity-and-authority.md) |
| `object-access-read` | `GET /act/<object>?meta=access` returns the caller's own `read`, `write`, `delete` and `manage` decisions for the object. | **default** | [HTTP API](../http-api.md) |
| `verb-access-read` | `GET /act/<object>:<verb>/access` returns which definition the path runs and the caller's own `read` and `execute` decisions. | **default** | [HTTP API](../http-api.md#your-own-access-to-a-verb) |
| `object-policy-read` | `GET /act/<object>?meta=policy` returns the policy only to whoever may set it: the object's owner, or the governing anchor's owner under inheritance. | **default** | [Identity and authority](../concepts/identity-and-authority.md) |
| `property-inheritance` | A declared property can inherit its value from an ancestor path. | **default** | [Store and query object data](../guides/object-data.md) |
| `property-max-bytes` | A declared property can carry `maxBytes`, the largest size in bytes of a value written to it. | **default** | [Store and query object data](../guides/object-data.md) |
| `prop-matchers` | Object `$policy` records and property ACLs accept `prop:<name>`, which admits each subject that the object's own property names: one name, or a list of names. A verb cannot change such a list where the object's own `$policy` names it. A verb policy refuses `prop:` with `400`. | **default** | [Identity and authority](../concepts/identity-and-authority.md) |
| `readers-matchers` | Verb policies accept `readers:<path>`, which admits whoever can read that object. | **default** | [Identity and authority](../concepts/identity-and-authority.md) |
| `object-policy-inheritance` | A `$policy` marked `inherit: true` governs descendants that have no policy of their own or nearer governing ancestor. | opt-in: `RESTACT_POLICY_INHERITANCE=1` | [Identity and authority](../concepts/identity-and-authority.md) |
| `object-create-policy` | A `$policy` with `inherit: true` accepts `create`, who may create an object below it. Without it `write` decides. | with `object-policy-inheritance` | [Identity and authority](../concepts/identity-and-authority.md#who-may-create-below-a-folder) |
| `creator-matcher` | `write` and `delete` of a `$policy` with `inherit: true` accept `creator`: the owner of the object written or deleted. | with `object-policy-inheritance` | [Identity and authority](../concepts/identity-and-authority.md#who-may-create-below-a-folder) |
| `object-read-inheritance` | A `$policy` with `inherit: ["read"]` lets its readers read the objects below it that have no `$policy`. The nearest object above with a `$policy` decides. | **default** | [Identity and authority](../concepts/identity-and-authority.md#share-what-is-below-a-folder) |
| `object-list-policy` | A `$policy` accepts `list`, who finds the object in listings, apart from `read`. Left out, whoever may read it finds it. | **default** | [Identity and authority](../concepts/identity-and-authority.md#who-finds-an-object) |
| `inherited-matcher` | The `read` list of an object `$policy` accepts `inherited`, which adds the readers the object would have from above without its own `$policy`. | **default** | [Identity and authority](../concepts/identity-and-authority.md#share-what-is-below-a-folder) |
| `ancestor-creation-guard` | The host blocks creation above another principal’s objects. Under `strict` binding, it also checks uploaded verb definitions anchored at or below the requested path. | With authentication. | [Configuration and operator exemption](../configuration.md#admin) |
| `governed-creation` | A first write is refused unless a governing policy covers its path or the write carries its own `$policy`. | opt-in: `RESTACT_GOVERNED_CREATION=1`, which requires `RESTACT_POLICY_INHERITANCE=1` or the host refuses to start | [Identity and authority](../concepts/identity-and-authority.md) |
| `caller-identity` | A verb can read its effective subject, roles, scopes and permitted claims through `identity`. | **default** | [Identity and authority](../concepts/identity-and-authority.md) |
| `caller-groups` | `identity.groups()` returns the caller's groups. | **default** | [Identity and authority](../concepts/identity-and-authority.md) |
| `identity-invoker` | `identity.invoker()` returns the originator of an authority-switched call, for a verb deployed with `?invoker=1`. | **default** | [Identity and authority](../concepts/identity-and-authority.md) |
| `path-scoped-tokens` | `POST /act/tokens/sub` mints a short-lived read-only token limited to a path prefix. | opt-in: `RESTACT_JWT_SECRET`, with `RESTACT_SUB_TOKENS` not set to `off` | [Add authentication](../guides/authentication.md) |
| `delegated-tokens` | A subject can grant another party bounded authority to act for it, with both identities visible. | opt-in: `RESTACT_JWT_SECRET`; `RESTACT_DELEGATION=off` turns it off | [Add authentication](../guides/authentication.md) |
| `delegated-client-actors` | A grant's actor can be a client program redeemed through a loopback code-and-PKCE flow. | with `delegated-tokens` | [Add authentication](../guides/authentication.md) |
| `identity-actor` | `identity.actor()` returns `delegated` when a delegation bounds the call (the actor's id on a host that discloses real identities). | with `delegated-tokens` | [Add authentication](../guides/authentication.md) |
| `identity-subject-kind` | `identity.subject-kind()` says whether the subjects a verb reads are `real` or `pairwise` (the default). | **default** | [Add authentication](../guides/authentication.md#what-a-verb-sees-of-the-caller) |
| `identity-real` | The operator set `RESTACT_IDENTITY_DISCLOSE_REAL`: verbs read real subjects and every claim. | with `RESTACT_IDENTITY_DISCLOSE_REAL` | [Configuration](../configuration.md) |

## Events, hooks and schedules

| Token | What it enables | When it is on | Guide |
|---|---|---|---|
| `lifecycle-hooks` | A committed `PUT` or `DELETE` runs the object's `onCreate`, `onChange` or `onDelete` verb. | **default**; off with `RESTACT_LIFECYCLE_HOOKS=off` | [Lifecycle hooks](../guides/lifecycle-hooks.md) |
| `event-subscriptions` | A verb can publish events and a client can tail a topic over Server-Sent Events. | **default**; off with `RESTACT_DISABLE_EVENTS=1` | [Schedules and subscriptions](../guides/schedules.md) |
| `event-publish-policy` | The `publish` list of an object's `$policy`, with `code:` entries, decides who publishes to its topic. | **default**; off with `RESTACT_DISABLE_EVENTS=1` | [Who may publish to a topic](../http-api.md#who-may-publish-to-a-topic) |
| `ephemeral-events` | A verb can publish an event that only the streams open with `?ephemeral=1` receive and that is never stored. | **default**; off with `RESTACT_DISABLE_EVENTS=1` | [Events for open streams only](../http-api.md#events-for-open-streams-only) |
| `verb-subscriptions` | A registered subscription runs a verb when an event arrives on a topic. | **default**; off with `RESTACT_DISABLE_EVENTS=1` | [Schedules and subscriptions](../guides/schedules.md) |
| `verb-subscriptions-read-gate` | Subscriptions are checked against the registrant's read access at registration and at every delivery. | **default**; same switch | [Schedules and subscriptions](../guides/schedules.md) |
| `targeted-invalidation` | Presentation responses carry `Restact-Read-Set` headers, and SSE accepts `?scope=subtree`. The headers are sent only while this token is advertised, never beyond it. | **default**; same switch, and omitted under `RESTACT_ISOLATION=process`, where a worker's reads never reach the parent | [Schedules and subscriptions](../guides/schedules.md) |
| `schedules` | A registered schedule runs a verb on an interval. | **default**; off with `RESTACT_DISABLE_SCHEDULES=1` | [Schedules and subscriptions](../guides/schedules.md) |
| `registration-outcomes` | A schedule or subscription records the outcome of its firings and deliveries. | **default** while schedules or event subscriptions are on | [Schedules and subscriptions](../guides/schedules.md) |

## Outbound calls and secrets

| Token | What it enables | When it is on | Guide |
|---|---|---|---|
| `secrets-management` | Credentials are created, rotated, shared and deleted at `/secrets/<name>`. A value goes to a separate backend and is never logged or returned. | opt-in: `RESTACT_SECRETS_URL` | [Secrets](../http-api.md#secrets) |
| `mediated-egress` | The host makes a bounded outbound HTTP call through a governed connector object. | opt-in: `RESTACT_EGRESS_ALLOW` and `RESTACT_EGRESS_CONNECTOR_PREFIX`, which need `RESTACT_SECRETS_URL` or an embedder's lookup | [Outbound calls and secrets](../guides/egress.md) |
| `llm-connector` | A verb that imports the `llm` interface can request a bounded text completion through a connector. | with `mediated-egress` | [Outbound calls and secrets](../guides/egress.md) |

## Operations and agents

| Token | What it enables | When it is on | Guide |
|---|---|---|---|
| `admin-reset` | `POST /admin/reset` wipes the host's data. | opt-in: `RESTACT_ADMIN_RESET` names who may call it | [Production checklist](../operate/production.md) |
| `admin-reown` | `POST /admin/reown` moves what one owner holds to another. | opt-in: `RESTACT_ADMIN_REOWN` with `sub:` matchers, and authentication configured | [Production checklist](../operate/production.md) |
| `admin-checkpoint` | The host can take filesystem snapshots or write diagnostic dumps of an in-memory store. Only filesystem snapshots support restore. | With a valid `RESTACT_ADMIN_CHECKPOINT` policy, a positive `RESTACT_CHECKPOINT_INTERVAL_SECS`, or both. PostgreSQL never advertises it. | [Storage and scaling](../operate/storage.md) |
| `mcp-facet` | A Model Context Protocol server is mounted at `/mcp`. | opt-in: `RESTACT_MCP=1` | [Use restactd from AI agents](../guides/ai-agents.md) |
| `mcp-delegated-tokens` | The `/mcp` facet admits a delegated token, bounded as over HTTP; a read-only grant refuses actions. | with `mcp-facet` and `delegated-tokens` | [Use restactd from AI agents](../guides/ai-agents.md) |

Every environment variable above is described in [Configuration](../configuration.md).

# Authoring REST:ACT verbs through restact-mcp

This bridge turns a REST:ACT host's verbs into MCP tools: every tool you can call
(`tools/list`) is a REST:ACT verb at some `<object>:<verb>` route, and the JSON object
you pass as a tool's arguments becomes that verb's input. restact-mcp itself holds no
authority of its own — every call runs as you, forwarding whatever bearer token you
were given, end to end.

## The forge workflow: write, deploy, call

1. Call `deploy_verb` with the object/verb name, its `kind` (`function` or `action`),
   and its `source` (JavaScript by default — see the language-specific section below).
   This writes the code to the host (`PUT`/`POST .../code`) as you.
2. Wait for a `notifications/tools/list_changed` notification. It arrives once the host
   has accepted the deploy and the new verb is live.
3. Call `tools/list` again — the newly deployed verb now appears as its own callable
   MCP tool, named the same way every discovered verb is.
4. Call it like any other tool.
5. When you're done experimenting, `delete_verb` removes the verb's code the same way,
   again followed by a `tools/list_changed` notification once it's gone.

This loop (write → deploy → list → call) is the whole point of the forge tools: an
agent can extend its own toolset at runtime, immediately use what it just wrote, and
clean up afterward.

## Finding your data — do this BEFORE writing a verb

A verb cannot discover the object landscape from the inside by walking the tree down
from the root — learn it from OUTSIDE, before you write one line of source.
`resources/list` enumerates every object the caller can currently see, and — when the
operator has configured one — the `restact-mcp:spec/openapi` resource (read it with
`resources/read`) is a service-authored OpenAPI document describing the data
landscape, often naming concrete example paths and shapes.

This matters because intermediate path segments are not objects in their own right.
If a host only ever stores data at `library/book/1`, `library/book/2`, ...
`library/book/n`, then `library` and `library/book` are intermediate segments with no
stored data of their own: querying the shape of `""` (the root) or of `library`
legitimately returns nothing (no properties, no children) at those exact paths, and
no in-verb call can tree-walk down to the stored objects starting from the root —
only the objects one segment BELOW an already-known path show up in that path's own
shape listing (see the language-specific section below for the one-segment-deep
gotcha in your source tier's own terms). Learn the landscape from the resources
above first; don't write a verb that assumes it can discover a path on its own.

One more trap this same blind spot causes: every data-plane property value the host
hands back — via `obj.get`/`obj.getAt`, or a plain `resources/read` — is a **string**,
regardless of what it looks like. A `pages` property holding the number 100 arrives
as `"100"`; an aggregation must coerce it explicitly (`Number(...)` in JavaScript)
before doing arithmetic with it, or it silently concatenates strings instead of
adding numbers.

## Input delivery: how your MCP arguments reach the verb

- **Actions** (`kind: action`, side-effecting) are invoked with `POST`; your MCP tool
  arguments are sent as the JSON request body.
- **Functions** (`kind: function`, side-effect-free) are invoked with `GET`; the same
  JSON arguments are sent as a GET body (unusual over plain HTTP, but this is exactly
  what a pure function taking structured input needs). Some hosts may
  alternatively accept `?input=` as a query parameter for functions when a GET body
  isn't practical for a given client.

Either way, from the verb's own perspective the request input always arrives as a
**UTF-8 string** — the host decodes your JSON body/query value to text before handing
it to the verb's `invoke` entry point. A verb author who wants structured input parses
that string themselves (see the JavaScript section's `JSON.parse` idiom below).

## Output: what you get back

A verb's return value becomes the tool result:

- A **string** return value passes through as the response body verbatim.
- **Media type.** A JavaScript or Python verb deployed without `produces` defaults to `application/json`, so it
  should return JSON (an object, array or JSON text). A verb that returns text sets `produces=text/plain`.
- An **object, array, number or boolean** return value is JSON-stringified.
- **`null`/`undefined`** (or no return at all) produces an empty body.
- An **uncaught error** is a `422` `script-error` tool error with a fixed `detail`. The runtime's
  message and source position are in `restact_failure`, sent only to a caller who may replace the
  verb's code. Error text also reaches the host's log, so never put secrets in it. A secret value on the secrets mount is not written by a tool: a
  person sets it with `restact call <path>:seal -` (stdin) or over HTTP, outside your context.

## HTTP verbs: your own status, `Location` and header fields

Deploy with `http: true` when the caller needs more than a body: `201 Created` with a
`Location`, a `404` or `422` that says why, a redirect, a download name. Only on a host
whose discovery lists `verb-http-handler` (else `deploy_verb` refuses it before sending
anything). Without it a verb answers `200` with its output.

- **Entry point.** A JavaScript or Python verb defines `handle(input)` instead of
  `invoke(input)` and returns `{status?, headers?, body?}`. `headers` is an object of
  names to strings; only `Content-Type`, `Content-Disposition`, `Cache-Control` (a
  function only: `no-store`, `must-revalidate`), `Content-Language` and `Location` are accepted. `body` is whatever `invoke` may return.
  Any other key, or a refused status or header, is `500 invalid-verb-response`.
- **Statuses.** A function (GET) may answer `200`, `204`, `400`, `403`, `404`, `409`,
  `410`, `415` and `422`; an action also `201` and `202`. `302` (function) or `303`
  (action) needs `redirects` set to `same-origin` or `listed-origins` and a `Location`.
  `401`, `429`, `5xx` and the rest are the host's, never the verb's. A status of `400`
  or more discards the verb's writes; its body is still sent.
- **Content type.** The `produces` type, or one named in `http_produces`.
- **`request_headers`.** `handle` can read only the request headers you list
  (`request.header("accept-language")`, `null` when absent). A name outside the host's
  ceiling, or one it never lets a verb read (credentials and the like), fails the deploy
  `400` naming `request_headers`.
- **`request_query`.** `handle` can read only the query parameters you list
  (`request.query("limit")`; `request.query_all` for a repeated one). `"*"` accepts and drops the
  rest. Needs the host's `verb-http-query` feature, and `http`; not allowed with `verify`. A caller sends them
  in the `__query` argument of the verb's tool (or the `query` argument of `call_function`/`call_action`), never in the body.
- **The tool result** is `{status, location?, body?}` in `structuredContent`; read what
  the verb returned at `structuredContent.body`. A status of `400` or more is a tool
  error with the same shape, opening "the verb answered NNN". A redirect is reported,
  never followed.
- **Redeploying** keeps the HTTP declaration, with or without other options;
  `http: false` drops it, except on a verb with a `verify` gate, which keeps it until `verify: "none"`.

```js
function handle(input) {
  if (input === "") return { status: 422, headers: { "content-type": "text/plain" }, body: "send the text" };
  const n = Number(obj.get("count") || 0) + 1;      // numbers each note
  obj.set("count", n);
  obj.setAt("demo/notes/" + n, "text", input);       // the new resource is a child object
  return { status: 201, headers: { location: apiRoot() + "/demo/notes/" + n, "content-type": "text/plain" }, body: "created" };
}
```

Deploy that as an action on `demo` with `http: true` and `http_produces: ["text/plain"]`; the `201` names the
child it created in `Location`.

### Signed webhooks

A receiver for GitHub, Stripe, Slack or a Standard Webhooks sender deploys with `verify`
(`github`, `stripe`, `slack` or `standard-webhooks`) and `verify_secret` (a reference under
the secrets mount whose `verifiers` member lists this route and owner; a tool can write that
member but not the value, which a person sets with `restact call <path>:seal -` or over HTTP), plus `http: true`,
an action, a concrete route and `exec: public`. A receiver may not hold `llm`: a new verb
does not hold it unless deployed with `llm: "allow"`, but a redeploy keeps a stored grant, so
pass `llm: "deny"` when you turn a verb that holds it into a receiver. Only on a host
whose discovery lists `webhook-verification`.
The host checks the signature and refuses a replay before the verb
runs, so the verb sees only verified deliveries. It never lists as a tool: the deploy result
says `reachable: "signed deliveries only"`, and a call through `/mcp` gets `403`
`signature-invalid`. Keep the receiver fast: write a work item keyed by an identifier in the
signed payload, answer `202`, and drain the items from a schedule. The full walk-through is the
"Receive signed webhooks" guide in the restact docs (`docs/guides/webhooks.md`).

## Verb-name grammar

A route is `<object>:<verb>`. The verb part must:

- start with a lowercase letter,
- contain only letters and digits after that (camelCase, e.g. `wordCount`,
  `bulkImport` — no underscores, hyphens, or other punctuation),

per the draft's addressing rules. A handful of names are reserved regardless of
casing: `get`, `list`, `create`, `update`, `set`, `delete`, and anything starting with
`on` (`onCreate`, `onUpdate`, ...) — these are reserved for built-in/lifecycle
semantics, not available to user-deployed verbs. The host rejects a violation of
either rule with `400` at deploy time, before your source is even looked at.

## What fails when

| Problem | When it surfaces | What you see |
|---|---|---|
| Invalid verb name (bad grammar or reserved) | At `deploy_verb` | `400` |
| Source doesn't parse (syntax error) | At `deploy_verb` | `422`, `restact_code: invalid-source` |
| Missing `function invoke(input)` entry point | At CALL time (not deploy!) | a script/runtime error, since the host has no way to check this without actually invoking |
| Capability/authorization denial (e.g. an undeclared `compose` edge, a policy-gated property) | At CALL time | `403` problem |

A syntax error is caught early (deploy-time, `422`) because the host compile-checks
(or, for JavaScript, parse-checks) the source before storing it. Everything that can
only be known by running the code — a missing entry point, a runtime type error, a
capability the verb wasn't granted — surfaces the first time the verb is actually
called, not before.

## Reading a deployed verb's source back

`GET {host}/act/<object>:<verb>/code` (with an `Accept` header naming the source
language, e.g. `text/javascript`) returns the verb's stored source. Useful for seeing
worked examples already deployed on a host you're pointed at, or for confirming what
you actually deployed.

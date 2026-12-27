# Coming from Express, FastAPI or Workers

If you've written an HTTP request handler, you already know the basic pattern.
A verb takes input and returns a response. The host decides which parts of the
request the verb can see and which operations it can perform. Try the
[Quickstart](quickstart.md) first if you haven't deployed a verb yet.

## One input, not a parameter map

Express handlers read `req.query`, `req.params` and `req.body`. FastAPI lets you
declare parameters in a function signature. A verb receives a single value,
`input`, through `invoke(input)`. Scripts receive text. Compiled components
can also handle binary input. To pass several values, send JSON and parse
it in the verb.

Send the request body or use `?input=` on a `GET`. Sending both returns `400`
because a cache could associate an answer based on the body with a URL keyed
by `?input=`. The server rejects undeclared query parameters with `400`
`invalid-input` before the verb runs. An HTTP verb can declare extra names
with `request_query` and read them with `request.query`. See
[Query parameters on a verb call](../http-api.md#query-parameters-on-a-verb-call).

For `notes/{id}:save`, the last segment of `obj.path()` gives you `{id}`.
A call to `notes/n1:save` returns `notes/n1` from `obj.path()`, so the ID is `n1`.
For other routes, use the segment that matches the placeholder. If the verb
has no object, `obj.path()` returns `null`. See [Find the object's own path](../guides/object-data.md#find-the-objects-own-path).

The `request` and `response` globals exist in every script verb. Calling either
without `http=true` ends the call with `500` `trap`. To read headers, set a
status code or redirect, deploy with `http=true` and declare the request
headers you read. See [HTTP verbs](../authoring-verbs.md#http-verbs-status-header-fields-and-redirects).

## Schemas describe a verb and do not check it

Validate input in the verb. The server publishes `input_schema` and
`output_schema` for clients and models, but it passes input through even
when it violates the schema.

At deployment, the server checks the schema itself. Use self-contained JSON
Schema 2020-12. If you include `$schema`, put it at the root and use the
2020-12 URI. Omit `$id` and `$anchor`, and keep every `$ref` inside the
document. Draft-07 keywords such as `definitions` return `400`, as does a
`$schema` naming another draft.

Zod 4's `z.toJSONSchema` and Pydantic v2's `model_json_schema` write 2020-12 by default. The older `zod-to-json-schema` package writes Draft-07, which the host refuses: use `z.toJSONSchema`, or rewrite its output to the rules in [Deploy a verb](../http-api.md#deploy-a-verb): the 2020-12 `$schema` or none, `$defs` for `definitions` with every `$ref` changed to match, and `prefixItems` for a tuple `items`.

## Declare the type of text output

restactd uses the `produces` value you set at deployment to choose the response type. A JavaScript or Python verb deployed without one answers `application/json`, which fits the object or array it returns, and a wasm component answers `application/octet-stream`. A verb that returns text sets `produces=text/plain` (`--produces` on `restact deploy`).

For `produces=text/html`, the host treats the HTML as untrusted and applies a [restrictive security policy](#html-from-a-verb).

## Querying a collection with obj.query

`obj.query` reads one page of objects under a path prefix. The store handles sorting and one filter per query.

- The prefix is empty or ends in `/`. `notes/` returns the objects under it, and `notes` fails the call with `invalid-input`, as `GET /act?prefix=notes` does.
- `predicate` is one `{key, value}` equality test, and `value` is a string. The string `"5"` matches both the stored string `"5"` and the stored number `5`. Passing a number as `value` throws.
- Values order by type first (strings, then numbers, booleans, arrays and objects), and a string orders as a string, so zero-pad numbers you store as text.
- A property cannot hold `null`: a verb that sets one gets `invalid-input`. Use `obj.remove` to clear a property.
- An integer must lie within ±(2^53−1); a larger one is refused with `invalid-input`.

The options, paging and cost are in [Query a subtree](../guides/object-data.md#query-a-subtree); removal is in [Remove a property](../guides/object-data.md#remove-a-property).

## Accessor names take over the data plane

In a framework a route called `get` is an ordinary route. Here the names `get`, `list`, `create`, `update`, `set` and `delete` are accessors: a verb with one of them, deployed on an object, runs in place of the matching plain request for that object's data (a `GET`, a `PUT` and so on). This lets an object present a computed representation while clients keep using plain `GET` and `PUT`. Pick another name for a verb that should stay a verb.

An accessor's `execute` policy covers only the method it serves. A verb's
`query` and `get-at`, the `GET /act` listing, event subscriptions and `?meta=`
still use the object's own `$policy`. To keep data private, set `$policy`
on the object or on a governing ancestor.

When you deploy a `get` or `list` accessor or send `PUT …/policy` for one, the
server can return a `Restact-Warning` header if `execute` is more restrictive
than the underlying read policy. This check requires management rights over
the resources it reads. Check the data policy even if you see no warning.
See [Accessor verbs and privacy](../guides/object-data.md#accessor-verbs-and-privacy)
and [Accessor verbs](../concepts/verbs-and-objects.md#accessor-verbs).

## A redeploy replaces the whole declaration

To change only the code, use `PUT /act/<route>/code`. It keeps the declaration.

A new `POST /act/modules` to an existing route resets many omitted options
to their defaults. Repeat `produces`, both schemas, `description`, `requires`,
`calls`, `fuel`, `mem_mb`, `wall_ms`, `runs_as` and `invoker` to keep them.
Normally you also need to repeat `http=true` and its header lists.

Several settings survive a redeploy by the owner.

- For `object`, `compose`, `event` and `llm`, omitting a flag keeps the stored
  decision, including a previous `deny`. A newly declared capability gets
  the same default as on first deployment.
- Omitting `verify` and `verify_secret` keeps the webhook signature check.
  In that case the server also keeps the existing `http` settings if you
  supply none. Send `verify=none` to remove the check.
- The server keeps the policy (`read`, `write`, `execute` and the owner)
  and all data-property declarations. Setting `exec=` replaces only `execute`.

See [Deploy a verb](../http-api.md#deploy-a-verb).

## What the script runners do not have

The sandbox runs JavaScript in QuickJS and Python in monty. If you're used to Node, Deno or CPython, check which APIs your code needs before uploading it.

- JavaScript has no `fetch`, `XMLHttpRequest`, `setTimeout`, `setInterval`, `AbortController`, `EventTarget`, `Headers`, `Request`, `Response`, `Blob`, `Buffer`, `process` or `Intl`, and no `require` or ES `import`. `Date` and `Math.random` work, and so do `atob`, `btoa`, `console`, `queueMicrotask` and a pure-computation part of the web platform: `TextEncoder`, `TextDecoder`, `URL`, `URLSearchParams`, `structuredClone` and `crypto.getRandomValues` and `randomUUID` (no `crypto.subtle`). [Write verbs in JavaScript](../guides/javascript.md#what-the-runner-provides-and-what-it-does-not) lists each with its limits.
- Python reads the host's clock and entropy as JavaScript does: `time.time()`, `datetime.datetime.now()` and an unseeded `random` work. `time.sleep()`, `os.urandom()`, `open()` and environment reads end the call with `unsupported operation (os/filesystem)`.

A function that reads the clock or random answers differently on each call, so pass the time in as input when the answer should depend only on it, or call from a [schedule](../guides/schedules.md) that does. A verb reaches the outside world only through the host-mediated paths in [Outbound calls and secrets](../guides/egress.md). The lists and the rest of the limits are in [what the runner provides](../guides/javascript.md#what-the-runner-provides-and-what-it-does-not) and [what the Python subset supports](../guides/python.md#what-the-python-subset-supports).

## HTML from a verb

A verb that produces HTML does not render as a page you can frame from anywhere. The host sends every verb response with `X-Content-Type-Options: nosniff` and a `Content-Security-Policy` of `default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'; sandbox`. The bare `sandbox` gives the response an opaque origin and blocks its scripts, forms and popups, and `frame-ancestors 'self'` lets only a page on the host's own origin put it in a frame. The verb must still escape what it renders, because the HTML is derived from data someone else uploaded: see the warning under [Deploy a verb](../http-api.md#deploy-a-verb).

An app on another origin fetches the HTML and shows it in a sandboxed `srcdoc` frame. The snippet is in [Show a verb's HTML in your app](../guides/browser-apps.md#show-a-verbs-html-in-your-app).

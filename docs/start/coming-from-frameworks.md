# Coming from Express, FastAPI or Workers

A verb is close to a request handler: you upload code, call it over HTTP and get a response. The differences below are the ones a developer arriving from a REST framework, a serverless platform such as Cloudflare Workers or a backend-as-a-service meets in the first hours. Each section says what the host does, why, and what to do instead, and points to the page that specifies it. Start with the [Quickstart](quickstart.md) if you have not deployed a verb yet.

## One input, not a parameter map

Express handlers read `req.query`, `req.params` and `req.body`, and a FastAPI signature declares its parameters. A verb receives one value, `input`, as a single string, because every verb, whatever its language, has the same `invoke(input)` entry point: the request body, or `?input=` on a `GET`. A request that carries both is refused `400`, so a response built from a body never sits under a URL keyed by `?input=`. A call takes no other query parameter unless the verb declared it: any other name is refused `400` `invalid-input` before the verb runs. An HTTP verb can declare names with `request_query` and read them with `request.query`; see [Query parameters on a verb call](../http-api.md#query-parameters-on-a-verb-call). To send several values, send JSON as the input and parse it in the verb.

A `{id}` in the route is not passed in either. The verb calls `obj.path()`, which returns the concrete path of the object it is bound to (`notes/n1` for a call to `notes/n1:save`), or `null` for a verb with no object; take the last segment for the id. See [Find the object's own path](../guides/object-data.md#find-the-objects-own-path).

Headers, the status code and redirects are not reachable by default. The `request` and `response` globals exist in every script verb, but a verb deployed without `http=true` that calls one ends the call `500` `trap`. Deploy with `http=true` and declare the request headers you read; see [HTTP verbs](../authoring-verbs.md#http-verbs-status-header-fields-and-redirects).

## Schemas describe a verb and do not check it

`input_schema` and `output_schema` are documentation for clients and models. The host never validates a call against them, since they exist to describe the verb and not to guard it, so a body that breaks the schema still reaches the verb, and the verb checks its own input. Each schema must be self-contained JSON Schema 2020-12: `$schema` only at the root and only the 2020-12 URI, no `$id` or `$anchor`, and every `$ref` pointing inside the document. Draft-07 spellings such as `definitions` are refused at deploy with `400`, and so is a `$schema` naming another draft.

Zod 4's `z.toJSONSchema` and Pydantic v2's `model_json_schema` write 2020-12 by default. The older `zod-to-json-schema` package writes Draft-07, which the host refuses: use `z.toJSONSchema`, or rewrite its output to the rules in [Deploy a verb](../http-api.md#deploy-a-verb): the 2020-12 `$schema` or none, `$defs` for `definitions` with every `$ref` changed to match, and `prefixItems` for a tuple `items`.

## Declare the type of text output

A framework infers the type from what you return. The host never guesses a type from the bytes; it uses the deployment's `produces`. A JavaScript or Python verb deployed without one answers `application/json`, which fits the object or array it returns, and a wasm component answers `application/octet-stream`. A verb that returns text sets `produces=text/plain` (`--produces` on `restact deploy`).

A verb that declares `produces=text/html` is a different case: its output is attacker-controlled HTML and the host wraps it in a restrictive policy, described under [HTML from a verb](#html-from-a-verb) below.

## Querying a collection with obj.query

`obj.query` reads one page of objects under a path prefix. It pushes one filter and the order down to the store and returns one page per call, so it is not a general query language:

- The prefix is empty or ends in `/`. `notes/` returns the objects under it, and `notes` fails the call with `invalid-input`, as `GET /act?prefix=notes` does.
- `predicate` is one `{key, value}` equality test, and `value` is a string. The string `"5"` matches both the stored string `"5"` and the stored number `5`. Passing a number as `value` throws.
- Values order by type first (strings, then numbers, booleans, arrays and objects), and a string orders as a string, so zero-pad numbers you store as text.
- A property cannot hold `null`: a verb that sets one gets `invalid-input`. Use `obj.remove` to clear a property.
- An integer must lie within ±(2^53−1); a larger one is refused with `invalid-input`.

The options, paging and cost are in [Query a subtree](../guides/object-data.md#query-a-subtree); removal is in [Remove a property](../guides/object-data.md#remove-a-property).

## Accessor names take over the data plane

In a framework a route called `get` is an ordinary route. Here the names `get`, `list`, `create`, `update`, `set` and `delete` are accessors: a verb with one of them, deployed on an object, runs in place of the matching plain request for that object's data (a `GET`, a `PUT` and so on). This lets an object present a computed representation while clients keep using plain `GET` and `PUT`. Pick another name for a verb that should stay a verb.

An accessor is also not an access boundary. Its `execute` policy covers the one method it serves, while a verb's `query` and `get-at`, the `GET /act` listing, event subscriptions and `?meta=` keep reading under the object's own `$policy`. To keep data private, set `$policy` on the object or on an anchor above it; a deploy of a `get` or `list` accessor, or a `PUT …/policy` on one, can warn with a `Restact-Warning` header when its `execute` is narrower than the read it fronts, but only when the caller manages what the check reads, so silence is not a guarantee. See [Accessor verbs and privacy](../guides/object-data.md#accessor-verbs-and-privacy) and [Accessor verbs](../concepts/verbs-and-objects.md#accessor-verbs).

## A redeploy replaces the whole declaration

Deploying a route that already exists with `POST /act/modules` re-declares the verb from the options you send, because a deploy is a full declaration and not a patch. An option you leave out goes back to its default. That covers `produces`, both schemas, `description`, `requires`, `calls`, `fuel`, `mem_mb` and `wall_ms`, `runs_as`, `invoker`, the `object`, `compose`, `event` and `llm` grants (a `deny` you do not repeat is lifted) and the `http=true` declaration with its header lists. Send every option each time.

The exception is `verify` and `verify_secret`: a redeploy that omits them keeps the webhook signature gate, and keeps the verb's declared `http` settings when the redeploy states none. Send `verify=none` to remove the gate.

Some state is not part of the declaration and survives a redeploy by its owner: the whole policy (`read`, `write`, `execute` and the owner) and the verb's data-property declarations. An `exec=` you send replaces `execute` and nothing else.

To replace only the code, use `PUT /act/<route>/code`, which keeps the declaration. See [Deploy a verb](../http-api.md#deploy-a-verb).

## What the script runners do not have

The JavaScript and Python tiers are small interpreters inside the sandbox, not Node, Deno or CPython. A verb has no network and no ambient authority, so what a framework gives you for free is missing:

- JavaScript has no `fetch`, `XMLHttpRequest`, `setTimeout`, `setInterval`, `AbortController`, `EventTarget`, `Headers`, `Request`, `Response`, `Blob`, `Buffer`, `process` or `Intl`, and no `require` or ES `import`. `Date` and `Math.random` work, and so do `atob`, `btoa`, `console`, `queueMicrotask` and a pure-computation part of the web platform: `TextEncoder`, `TextDecoder`, `URL`, `URLSearchParams`, `structuredClone` and `crypto.getRandomValues` and `randomUUID` (no `crypto.subtle`). [Write verbs in JavaScript](../guides/javascript.md#what-the-runner-provides-and-what-it-does-not) lists each with its limits.
- Python reads the host's clock and entropy as JavaScript does: `time.time()`, `datetime.datetime.now()` and an unseeded `random` work. `time.sleep()`, `os.urandom()`, `open()` and environment reads end the call with `unsupported operation (os/filesystem)`.

A function that reads the clock or random answers differently on each call, so pass the time in as input when the answer should depend only on it, or call from a [schedule](../guides/schedules.md) that does. A verb reaches the outside world only through the host-mediated paths in [Outbound calls and secrets](../guides/egress.md). The lists and the rest of the limits are in [what the runner provides](../guides/javascript.md#what-the-runner-provides-and-what-it-does-not) and [what the Python subset supports](../guides/python.md#what-the-python-subset-supports).

## HTML from a verb

A verb that produces HTML does not render as a page you can frame from anywhere. The host sends every verb response with `X-Content-Type-Options: nosniff` and a `Content-Security-Policy` of `default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'; sandbox`. The bare `sandbox` gives the response an opaque origin and blocks its scripts, forms and popups, and `frame-ancestors 'self'` lets only a page on the host's own origin put it in a frame. The verb must still escape what it renders, because the HTML is derived from data someone else uploaded: see the warning under [Deploy a verb](../http-api.md#deploy-a-verb).

An app on another origin fetches the HTML and shows it in a sandboxed `srcdoc` frame. The snippet is in [Show a verb's HTML in your app](../guides/browser-apps.md#show-a-verbs-html-in-your-app).

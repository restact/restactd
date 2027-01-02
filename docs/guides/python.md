# Write verbs in Python

Upload a Python file and call it over HTTP. The host stores the source and
runs it with monty, a Python interpreter written in Rust. Your script runs
in the same sandbox and under the same limits as other verbs.

monty supports a subset of Python. Before porting an existing script, check
the supported syntax and modules below. For details across languages, see
the [authoring reference](../authoring-verbs.md).

## Prerequisites

- A running restactd with the Python tier enabled. [Install](../start/install.md) shows how to build the runner; a host without it answers `415` to a Python upload.
- `curl`. Commands use `localhost:8080`, and `-g` keeps curl from treating `{id}` as a glob.

Check discovery for the Python media type, text/x-python. The other languages
listed depend on which runners the host has installed.

```sh
curl -s localhost:8080/.well-known/restact | grep -o '"acceptedSourceLanguages":\[[^]]*\]'
```

```text
"acceptedSourceLanguages":["application/wasm","text/javascript","text/x-python"]
```

## A function you can call with GET

1. Write the verb. It defines `invoke(input)`, where `input` is the request body or `?input=` value as a string. The bytes are decoded as UTF-8, with each ill-formed sequence replaced by U+FFFD, and a call with no input passes `""`.

   ```python
   # hello.py
   def invoke(input):
       name = input.strip() or "world"
       log("greeting " + name)
       return {"greeting": f"Hello, {name}!", "length": len(name)}
   ```

2. Deploy it as a function. `lang=text/x-python` names the language.

   ```sh
   curl -gX POST -H 'Content-Type: text/x-python' --data-binary @hello.py \
     'localhost:8080/act/modules?verb=py:hello&kind=function&lang=text/x-python'
   ```

   The `201` body lists the imports the verb ended up with and its content hash.

3. Call it.

   ```sh
   curl -g 'localhost:8080/act/py:hello?input=Ada'
   ```

   ```json
   {"greeting":"Hello, Ada!","length":3}
   ```

The runner turns the return value into the response body.

- A `str` passes through unchanged. For plain text, set `produces=text/plain`
  at deploy time because the default for scripts is `application/json`.
- `bytes` pass through unchanged too. Set `produces` to the appropriate media
  type, or use `application/octet-stream` for arbitrary bytes.
- `None` gives an empty body. The runner serializes a `dict` with `str` keys,
  a `list`, a number or a `bool` as JSON.

Other values are this runner's own choice, so do not count on another host to treat them the same way. Most come back tagged, at any depth:

| Value | JSON |
|---|---|
| `collections.deque` | a plain array |
| `tuple`, `set`, `frozenset` | `{"$tuple":[...]}`, `{"$set":[...]}`, `{"$frozenset":[...]}` |
| `bytes` inside a list or dict | `{"$bytes":[104,105]}` |
| a `dict` with a key that is not a `str` | `{"$dict":[[key,value],...]}` |
| `nan`, `inf`, `-inf` | `{"$float":"nan"}`, `{"$float":"inf"}`, `{"$float":"-inf"}` |
| an instance of a class or dataclass, including what `obj.shape()` and `obj.query()` return | `{"$dataclass":{...},"name":"A"}` |
| a named tuple | `{"$namedtuple":{...},"name":"Pt"}` |
| a date, time, `timedelta` or time zone | a plain object of its fields |
| anything else | another `$` object, such as `{"$repr":"(1+2j)"}` |

A value nested more than 200 levels deep, an `int` over 14,000 bits or more than 16 MiB of JSON fails the call `422` `script-error`. When a client will read the result, return a `str`, `bytes`, `None` or JSON-shaped data.

Replace a verb's source with `PUT /act/py:hello/code` and the same `Content-Type`; the response is `204`. `GET` on the same path with `Accept: text/x-python` returns the stored source.

A script that does not parse is refused at upload. Unsupported syntax is caught there too, with the interpreter's own message:

```sh
curl -gX POST -H 'Content-Type: text/x-python' --data-binary 'def invoke(i):
    yield i' 'localhost:8080/act/modules?verb=py:bad&kind=function&lang=text/x-python'
```

```json
{"detail":"Traceback (most recent call last):\n  File \"verb\", line 2, in <module>\n    yield i\n    ~~~~~~~\nNotImplementedError: The monty syntax parser does not yet support yield expressions","restact_code":"invalid-source","restact_verb":":bad","status":422,"title":"Unprocessable Entity","type":"about:blank"}
```

## What the Python subset supports

The entry point receives text and can return text, bytes or structured data.
The interpreter version string is `3.14.0 (Monty)`.

These work:

- `def`, `lambda`, closures, recursion (capped at 1000 frames), default arguments, `*args` and unpacking such as `a, *b = [1, 2, 3]`.
- `if`, `for`, `while`, `try`/`except`/`raise`, `assert`.
- List, dict and set comprehensions, slicing (`s[::-1]`), f-strings including format specs (`f"{x:.2f}"`).
- `class` definitions, `%` string formatting and `str.format`.
- `eval()` and `exec()`, described below.
- `str`, `int` (arbitrary size), `float`, `bool`, `list`, `dict`, `set`, `tuple`, `bytes`, and builtins such as `len`, `sorted`, `sum`, `range`, `isinstance` and `type`.
- `async def` helpers driven from a plain `invoke` with `asyncio.run(...)`, such as `return asyncio.run(double(21))`.
- `match` statements and dataclass `field`.
- `import json`, `re`, `math`, `sys`, `typing`, `asyncio`, `collections`, `itertools`, `functools`, `datetime`, `time` (the clock, not `sleep`), `random`, `hashlib` (digests; not `file_digest` or `scrypt`), `csv`, `bisect`, `tomllib`, `decimal` and the string functions of `os.path`.

Code outside the subset fails in one of two places.

Refused at upload (`422` `invalid-source`), before the verb is stored:

- A script that does not parse.
- Generators (`yield`) and other unsupported statements (`del`, class inheritance, `async for`/`async with`).
- `async def invoke` and `async def handle`: the host calls the entry point directly, so it must be a plain `def`. An `async def invoke` that is the script's last top-level binding of `invoke` is refused at upload (`422` `invalid-source`) when the script has no usable `handle`, and an `async def handle` likewise when it binds no `invoke`; a decorated one is left to the call.

Not detected at upload, so the verb deploys and fails when the call gets there:

- `time.sleep()`, `os.urandom()`, `open()`, directory listing (`os.listdir`, `os.scandir`, `os.walk`, `Path.glob`, `Path.rglob`, `Path.iterdir`), `os.path` existence and stat checks, path resolution (`os.path.realpath`), and environment reads end the call `422` `script-error` with `unsupported operation (os/filesystem)`.
- `socket`, `subprocess` and other modules not listed above raise `ModuleNotFoundError`, which a script can catch with `except ImportError`.
- An entry point that returns a coroutine anyway (one bound another way, or the `async def handle` of an HTTP verb) fails the call with `422` `script-error`, and so does one that returns `asyncio.gather(...)`. Drive coroutines from a plain `invoke` with `asyncio.run(...)`.

Apart from those coroutines and the size and depth limits, a returned value with no plain JSON form is not a failure: it comes back as shown [above](#a-function-you-can-call-with-get).

`print()` does not reach the response; use `log()`.

`time.time()`, `datetime.datetime.now()` and `datetime.date.today()` read the host's wall clock, to the millisecond, the same clock a JavaScript verb's `Date.now()` reads. The local zone is UTC, so a naive `now()` is UTC time. `time.monotonic()` follows the same wall clock, so it steps if the host's clock does. `time.process_time()` is always `0.0`. `random` without `random.seed(...)` starts from fresh host entropy on each call, as `Math.random` does; it is not a cryptographic generator. A function that reads the clock or `random` gives a different answer on each call, which defeats caching and makes its answer depend on more than its input. Read the clock in an action, or pass the time in as input, so that a function depends only on its input and object data.

`eval(source)` and `exec(source, namespace)` run inside the same sandbox, with the script's own names and the same limits, and add no reach the script does not already have. Never pass caller input to them. The code would run with the verb's authority, including `runs_as=owner`, so a caller who controls the string controls what the verb does.

## An action that uses object data

An entity verb is bound to an object. Inside the script, `obj` reads and writes that object's data.

```python
# visit.py
def invoke(input):
    v = obj.get("visits")
    n = (v if isinstance(v, int) else 0) + 1
    obj.set("visits", n)
    log("visit " + str(n))
    return {"visits": n, "properties": obj.shape().properties}
```

```sh
curl -gX POST -H 'Content-Type: text/x-python' --data-binary @visit.py \
  'localhost:8080/act/modules?verb=guests/%7Bid%7D:visit&kind=action&lang=text/x-python'
curl -gX POST localhost:8080/act/guests/g1:visit
curl -gX POST localhost:8080/act/guests/g1:visit
curl localhost:8080/act/guests/g1
```

```json
{"visits":1,"properties":[]}
{"visits":2,"properties":["visits"]}
{"visits":2}
```

On the first visit, the list of properties is empty because it shows only
committed data. The new visit count commits when the action succeeds and
appears in the list on the second visit.

`obj.get` returns `None` if the property is missing or the caller can’t read
it. If you deploy with `kind=function`, a write fails with `403` and
`forbidden-side-effect`.

The runner stores each property as text or JSON.

| Python | Stored as | Read back as |
|---|---|---|
| `str` | `text` | the same `str` (`"5"` stays a `str`) |
| `int`, `float`, `bool`, `list`, `dict` | `json` | the same type (an integral float is stored as an int) |
| `None` | refused: `invalid-input` (`422`); use `obj.remove` | n/a |
| `tuple`, `set`, `frozenset`, `bytes`, a dict with a non-`str` key, `nan`/`inf`, dates, paths, exceptions, functions, class instances (at any depth; `None` is allowed only inside a list or dict) | refused: `invalid-input` (`422`) before the call reaches the host | n/a |
| an `int` outside ±(2^53−1) (incl. big ints) | refused by the runner: `invalid-input` before the call reaches the host | n/a |
| a `float` of magnitude 2^53 or more, or nesting deeper than 64 levels | refused by the host: `invalid-input` | n/a |

For `obj.set_at_if`, `obj.update_at_if` and `obj.remove_at_if`, `expected` maps the same way, and `None` or leaving it out means "absent". Query rows carry the same typed `.properties` and `.order_value`.

| Call | Does |
|---|---|
| `obj.get(name)`, `obj.set(name, value)` | Read or write a property of the bound object. |
| `obj.get_at(path, name)`, `obj.set_at(path, name, value)` | Read or write a property of another object, checked against the caller. |
| `obj.get_many_at(path, names)` | Read several properties of one object in one call (feature `object-get-many`). Returns a `dict` with a key for each name in `names`, a list or tuple, that `get_at` would give a value for. See [Read several properties at once](object-data.md#read-several-properties-at-once). |
| `obj.delete()`, `obj.delete_at(path)` | Delete the bound object or another object (feature `object-delete`), checked as a data-plane `DELETE` by the principal the verb runs as. `delete` takes no arguments. Raises `not-found`, `forbidden`, `governing-anchor`, or `object-binding` when strict binding would cascade to a verb; a later write to the path raises `conflict`. See [Authoring verbs](../authoring-verbs.md). |
| `obj.remove_bytes()`, `obj.remove_bytes_at(path)` | Remove the binary value of the bound object or of another object (feature `object-binary-write`), authorized as `set-bytes` is. Succeeds where there is no binary value. |
| `obj.remove(name)`, `obj.remove_at(path, name)` | Remove a property of the bound object or of another object, checked against the caller like a write. Removing an unset property succeeds. `remove` raises `not-found` when the bound object holds no data, and `remove_at` raises `not-found` when no object is stored at `path`. |
| `obj.remove_at_if(path, name, expected=None, compare=None)` | `remove_at` only if the property `compare` (default `name`) equals `expected` (feature `object-remove-if`). Raises `not-found` for an absent object and `precondition-failed` for a differing value. See [Remove a property](object-data.md#remove-a-property). |
| `obj.shape()`, `obj.shape_at(path)` | An object with `.properties`, `.children` and `.verbs` lists. At most the first 10,000 direct children in path order are examined, readable or not, so the bound counts children the caller cannot read. Use `obj.query` to see them all. |
| `obj.get_bytes()`, `obj.get_bytes_at(path)` | The binary value of the bound or another object as `(content_type, data)`, or `None` when there is none. |
| `obj.path()` | The concrete path the verb was invoked on, for example `pages/home`, or `None` for an unbound verb. |
| `obj.set_at_if(path, name, value, expected=None)` | Write only if the current value equals `expected` (`None` means absent). Raises an error carrying `precondition-failed` otherwise, always and without comparing for a caller who may write but not read the property, so bound a retry loop. |
| `obj.update_at(path, name, value)`, `obj.update_at_if(path, name, value, expected=None, compare=None)` | Write only if an object is stored at `path` (feature `object-update`), and for the second only if the property `compare` (default `name`) equals `expected`. Raises `not-found` for an absent object and `precondition-failed` for a differing value. See [Write only to an object that exists](object-data.md#write-only-to-an-object-that-exists). |
| `obj.query(prefix=None, order_by=None, descending=False, predicate=None, limit=None, cursor=None)` | A page of objects under a path prefix (empty or ending in `/`; any other prefix, or one ending in `/` that no object path can begin with, fails the call with `invalid-input`). See below. |
| `obj.query_select(prefix, properties, order_by=None, descending=False, predicate=None, limit=None, cursor=None)` | `obj.query` whose rows carry only the names in `properties`, which may be empty (feature `verb-object-query-select`). `prefix` must be given; `None` is the whole store. |
| `obj.get_many_at(path, names)`, `obj.get_many_at(path, names, max_bytes=…)` | Several properties of one object in one call, as a `dict` (feature `object-get-many`). With `max_bytes` it returns an object with `.properties` and `.too_large` and leaves out each value of more bytes; `query` and `query_select` take it too. `None` is refused. See [Read a value that may be very large](object-data.md#read-a-value-that-may-be-very-large). |

`get_bytes` returns a `BinaryValue` named tuple, so `content_type, data = obj.get_bytes()` unpacks. A value over 6 MiB (a quarter of the script heap) raises `RuntimeError` with the code `memory-limit`; read it from a [Rust verb](rust.md). Return `bytes` to send them back unchanged.

`obj.query` returns a page with `.objects` and `.cursor`. Each row has `.path`, `.properties` (a dict of the properties the caller may read) and `.order_value`. `predicate` is a dict `{"key": ..., "value": ...}`. `.cursor` is `None` once the result is exhausted; otherwise pass it straight back as `cursor=` to read the next page. A page may be shorter than `limit`, even empty, and still have a cursor:

```python
def invoke(input):
    paths = []
    cursor = None
    while True:
        page = obj.query(prefix=(obj.path() or "") + "/", order_by="title", limit=200, cursor=cursor)
        for row in page.objects:
            paths.append(row.path)
        cursor = page.cursor
        if cursor is None:
            return paths
```

The host clamps `limit` to a per-call maximum. See [Store and query object data](object-data.md) for ordering, predicates and the cursor.

### What a read sees after a write

`obj.get`, `obj.get_at` and `obj.get_many_at` see writes from the current call. `obj.query`,
`obj.query_select`, `obj.shape` and `obj.shape_at` see only committed data. Until a write commits,
a query still filters and sorts on the old value. New objects don’t appear
yet, and objects marked for deletion still do. This keeps page order and
cursors independent of pending writes. Use `get` to read back a pending change.

`obj.set_at_if`, `obj.update_at_if` and `obj.remove_at_if` compare with committed data too.
After `obj.set("status", "closed")`, a comparison on the verb's own object still sees the
old status, although `obj.get_at` shows the new one. Do not set or remove a property and then
compare it in the same call.

On the bound object, the host holds `set`, `remove`, `delete` and `remove_bytes`
until the call succeeds. On another object, `set_at`, `update_at`, `remove_at`, `delete_at`
and `remove_bytes_at` normally commit immediately, so a later `query` can see
them. With `atomic-invocation` or an HTTP verb, the host holds those writes too.

Save this action as close.py to see how the two reads differ.

```python
def invoke(input):
    obj.set("status", "closed")
    page = obj.query(prefix="tickets/", predicate={"key": "status", "value": "open"})
    return {
        "get": obj.get("status"),
        "open": [row.path for row in page.objects],
    }
```

```sh
curl -X PUT -H 'Content-Type: application/json' --data '{"status":"open"}' localhost:8080/act/tickets/1
curl -X PUT -H 'Content-Type: application/json' --data '{"status":"open"}' localhost:8080/act/tickets/2
curl -gX POST -H 'Content-Type: text/x-python' --data-binary @close.py \
  'localhost:8080/act/modules?verb=tickets/%7Bid%7D:close&kind=action&lang=text/x-python'
curl -X POST localhost:8080/act/tickets/1:close
```

The verb writes `closed` and then queries for `open` tickets. `obj.get` answers with the new value, and the query still lists `tickets/1`:

```json
{"get":"closed","open":["tickets/1","tickets/2"]}
```

The write committed when the call returned, so calling `close` on `tickets/2` afterwards no longer lists `tickets/1`:

```sh
curl -X POST localhost:8080/act/tickets/2:close
```

```json
{"get":"closed","open":["tickets/2"]}
```

## Ask a model

`llm.complete(request)` makes one text completion through a connector. The verb needs the `llm` grant (deploy it with `llm=allow`) and cannot be a `function`. The request is one dict, and a key it does not have is refused with `invalid-input`:

```python
def invoke(input):
    r = llm.complete({
        "connector": "ws/1/connectors/anthropic",
        "system": "Answer in one sentence.",
        "messages": [{"role": "user", "content": input}],
        "max_output_tokens": 200,
    })
    return {"text": r.text, "tokens": r.usage.output_tokens}
```

`connector` and `messages` (a non-empty list of `role`/`content` dicts, where `role` is `"user"` or `"assistant"` and the host refuses any other) are required; `system`, `model`, `max_output_tokens` and `temperature` are optional, and `None` counts as left out. A `temperature` must be finite and is passed to the provider as given. The result has `.text`, `.dropped_content` (true when the host left a non-text block of the provider's response out of `.text`), `.stop_reason`, `.model` and `.usage` (`input_tokens`, `output_tokens`, `cache_read_tokens`, `estimated_usd_micros`, `meter_tier`). A bad field raises `RuntimeError` with the code `invalid-input` and the field named. Treat `.text` as untrusted input.

## Read the caller

```python
def invoke(input):
    return {
        "subject": caller.subject(),
        "anonymous": caller.is_anonymous(),
        "roles": caller.roles(),
        "scopes": caller.scopes(),
        "groups": caller.groups(),
        "kind": caller.subject_kind(),
        "actor": caller.actor(),
    }
```

`caller.actor()` is the string `delegated` when the request runs under a delegated token (the actor's id on a host that discloses real identities), else `None`. `caller.invoker()` is the principal on whose behalf the whole call tree runs. It ends the verb with `403` unless the verb was deployed with `?invoker=1`, so the example leaves it out; see [Who started the call](../authoring-verbs.md#who-started-the-call).

Without authentication, a call returns
`{"subject":null,"anonymous":true,"roles":[],"scopes":[],"groups":[],"kind":"pairwise","actor":null}`.
With a bearer token, the subject defaults to an opaque pairwise identifier.
`caller.subject_kind()` returns `"pairwise"`, or `"real"` on a host that
discloses identities. `caller.claim()` returns `None` except for names the
operator lists.

To record the real subject, call `obj.set_subject(name)` or
`obj.set_subject_at(path, name)`. On a pairwise host, callers outside the
verb owner’s chain need the `identity:disclose` scope.

[Add authentication](authentication.md) covers token setup.
[Identity and authority](../concepts/identity-and-authority.md) explains when
a verb runs as the caller and when it runs as the owner.

## Call another verb

`compose(verb, input)` runs another verb and returns its output as a string. `compose_limited` does the same [within a limit you set for that call](composition.md#limit-one-call).
List every verb you call in `calls=` at deploy time. Before you try this example,
deploy the shout function from the JavaScript guide linked below, then save
this action as loud.py.

```python
def invoke(input):
    shouted = compose("util:shout", "hello " + input)
    return shouted + "!"
```

```sh
curl -gX POST -H 'Content-Type: text/x-python' --data-binary @loud.py \
  'localhost:8080/act/modules?verb=py:loud&kind=action&lang=text/x-python&calls=util:shout&produces=text/plain'
curl -gX POST --data-binary ada localhost:8080/act/py:loud
```

```text
HELLO ADA!
```

This assumes a `util:shout` verb exists, such as the one in [Write verbs in JavaScript](javascript.md#call-another-verb). Verbs can call across languages. [Compose verbs](composition.md) covers budgets, errors and cycles.

## Handle errors

An uncaught exception becomes a `422` with `restact_code: script-error` and a fixed `detail`. The exception and the line it came from are in `restact_failure`, sent only to a caller who may replace the verb's code; see [Errors](../reference/errors.md#a-failed-verbs-runtime-message). A failed lifecycle hook, schedule or subscription firing also writes the traceback to the host's log. Keep secrets out of messages.

A failure in a host capability, such as a denied write or an undeclared `compose`, raises `RuntimeError`. The structured code is inside the message, between `\u0001` characters:

```python
def host_code(e):
    m = str(e)
    return m.split("\u0001")[2] if m.startswith("\u0001restact-host-error\u0001") else None

def invoke(input):
    try:
        compose("util:shout", "x")      # not listed in calls=
    except RuntimeError as e:
        return {"code": host_code(e)}
    return "no error"
```

```json
{"code":"not-declared"}
```

If a [declared property’s](../authoring-verbs.md#a-refused-write-of-a-declared-property-ends-the-call) `acl` or `final` rule blocks a write, catching the exception won’t save the call. The host returns the refusal and discards any pending writes.

Rethrow what you do not handle: an uncaught host error reaches the caller with its original status (`403` for `forbidden`), while a replacement exception keeps the code only if its message carries the tag, and otherwise becomes a generic `script-error`. A tag you write yourself cannot claim a code only the host may raise, such as `quota` or `unauthorized`: that is answered `422` `invalid-input`, unless the host itself raised that code earlier in the same request. A tag you write with `script-error`, the code of an uncaught exception, is answered `422` `invalid-input` too. In a composed call, `verb-not-deployed`, and only that code, means nothing is deployed at the route; any other code, `not-found` included, is a refusal. See [Distinguishing host errors](../authoring-verbs.md#distinguishing-host-errors-both-scripting-tiers).

## Limits

Each invocation runs under per-request limits that discovery reports under `defaultCapabilities`: 200 million compute units, 2 seconds and 32 MiB by default. The runner caps its own heap at 24 MiB.

- A loop that never ends, or a very large comprehension, stops with `429` and `restact_code: cpu-budget`.
- Unbounded recursion stops with a Python `RecursionError` in a `script-error`.
- Source is parsed on every invocation, out of the run fuel, so keep hot scripts small and give a large source a higher `?fuel=` (a deploy over 65,536 bytes without one warns; see [Capabilities and budgets](../concepts/capabilities-and-budgets.md#metering)).

## Editor completion and type checks

`obj`, `caller`, `llm`, `log`, `api_root`, `compose`, `compose_limited`, `publish` and `publish_ephemeral` are installed by the runner, so an editor reports them as undefined. [`sdk/python/restact.pyi`](../../sdk/python/restact.pyi) and [`sdk/python/__builtins__.pyi`](../../sdk/python/__builtins__.pyi) declare them for Pyright and Pylance; mypy needs a `TYPE_CHECKING` import. A release carries both files too: in `share/restactd/types/python/` in the `restactd` archives (and at `/usr/local/share/restactd/types/python/` in the images), in `share/restact/types/python/` in the `restact` client archive. [`sdk/README.md`](../../sdk/README.md#editor-types-for-javascript-and-python-verbs) has the setup. The stubs list only what the Python runner provides. `publish` is described in [Write verbs: Python](../authoring-verbs.md#python-server-side-no-toolchain).

## Next steps

- [Store and query object data](object-data.md): the data plane and what verbs can do with it.
- [Compose verbs](composition.md): shared budgets and run-as-caller through a call chain.
- [Language tiers](../concepts/language-tiers.md): how the interpreted tiers differ from compiled verbs.
- [Authoring reference](../authoring-verbs.md): every global and the compiled-verb path.

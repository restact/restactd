# Language tiers

Every verb runs as a WebAssembly component in one sandbox. What differs is how it gets there. You can bring a compiled component, or upload JavaScript or Python source that the host interprets inside a shared runner component.

| Tier | You upload | Needs a toolchain | Who runs it |
|---|---|---|---|
| Component | a `.wasm` built for `wasm32-wasip2` | yes | the component itself |
| JavaScript | a `.js` source file | no | the shared QuickJS runner |
| Python | a `.py` source file | no | the shared monty runner |

The upload names its language with the `?lang=` query parameter on `POST /v1/modules` (`lang=text/javascript` or `lang=text/x-python`), or with the `Content-Type` header on a `PUT` to `…:verb/code`. A server accepts only the languages in `service.acceptedSourceLanguages` in [discovery](discovery.md). A language the server does not offer returns `415 unsupported-language`. On `POST /v1/modules`, a body that is not WebAssembly and has no `?lang=` is read as a component and fails with `400 invalid-component`, whatever its `Content-Type`.

## Components

Any language that compiles to a WASI 0.2 component can write a verb. Rust is the reference path, with an SDK crate (`sdk/rust/`) that hides the binding boilerplate. The component targets a WIT world, and that world is its capability list. The host rejects imports outside the offered interfaces at upload. Components get the full capability surface with per-verb enforcement, and they handle binary input and output. See [Write verbs in Rust](../guides/rust.md).

## JavaScript

A JavaScript verb defines `function invoke(input)`. The host stores the source and, on each request, passes it with the request input to one trusted QuickJS runner component. Nothing is compiled per upload, so the host has no compiler to attack.

The runner exposes the host capabilities as globals: `log`, `compose`, `publish`, `obj` (`get`, `set`, `getAt`, `setAt`, `setAtIf`, `query`, `path`, `shape`, `shapeAt`), `llm` and `caller` (`subject`, `isAnonymous`, `roles`, `scopes`, `groups`, `claim`). The runner caps its heap at 24 MiB and its stack at 512 KiB, below the host limits. A script that recurses without end overflows the stack and the request fails with `500` and `restact_code: trap`; the host is unaffected. A source that does not parse is rejected at upload with `422`. See [Write verbs in JavaScript](../guides/javascript.md).

## Python

A Python verb defines `def invoke(input)`. It is interpreted by monty, a Python interpreter written in Rust, embedded in a runner component. monty implements a subset of the language, and the runner narrows it further:

- `log`, `compose` and `publish` are functions. `obj` and `caller` are host-provided objects in snake_case: `obj.get`, `set`, `get_at`, `set_at`, `shape`, `shape_at` and `caller.subject`, `is_anonymous`, `roles`, `scopes`, `groups`, `claim`. `obj.path`, `obj.query` and `obj.set_at_if` exist only in JavaScript.
- Input is a `str`. Return a string, or a dict or list that is serialised as JSON; `None` gives an empty body.

What runs, checked against the pinned runner:

- Works: functions, lambdas, default arguments, `*args` and `**kwargs` parameters, decorators, `global` and `nonlocal`, comprehensions (list, dict, set) and generator expressions, f-strings with format specs and `!r`, `try`/`except`/`else`/`finally`, `raise ... from`, `assert`, the walrus operator, type annotations, slicing, big integers, and `async def` with `await`, `asyncio.run` and `asyncio.gather`.
- Rejected at upload with `422 invalid-source`: `class` definitions, `yield` (generator functions) and `match` statements.
- Missing: `str.format` and `%` formatting with a tuple raise `script-error`. Use f-strings.
- Imports: `json`, `re`, `math`, `sys`, `typing`, `asyncio` and `datetime.date` work. `os`, `pathlib` and `datetime.datetime.now` import, but anything that touches the operating system fails with `script-error: unsupported operation (os/filesystem)`, and so does `open`. Other modules, for example `time`, `socket`, `subprocess`, `collections`, `itertools`, `functools`, `random` and `hashlib`, fail with `ModuleNotFoundError`. There are no third-party packages.
- Exceptions: you can catch builtin exceptions, including `RecursionError`. An uncaught one returns `422 script-error` with the traceback.
- Limits: recursion is capped at 1000 frames and the heap at 24 MiB. Exceeding the heap raises `MemoryError`.

A source that does not parse is rejected at upload with `422`. See [Write verbs in Python](../guides/python.md).

## Shared properties of the script tiers

- Input arrives as text. Output is coerced to text: a string passes through, and an object or list is serialised as JSON. For binary payloads, use a component.
- An uncaught error becomes a `script-error` whose message is returned to the caller. Do not put secrets in error messages.
- The script is parsed on each invocation. Keep scripts small.
- Both runners are part of the trusted computing base. Every script verb shares one runner, so capability checks happen in the host at run time, not through a per-verb import list. See the [Security model](../architecture/security-model.md).
- A runner is optional. A server started without one omits that language from discovery.

## Choosing a tier

Use JavaScript or Python for glue logic, data shaping and quick iteration: you can upload with `curl` and edit in place. Use a component when you need binary data, a language with a mature ecosystem, or the tightest control over which interfaces the verb imports. A script and a component can call each other with `compose`; the caller cannot tell which tier a callee uses.

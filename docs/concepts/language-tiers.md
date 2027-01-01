# Language tiers

restactd runs uploaded code in a WebAssembly sandbox. Upload a compiled component directly, or send JavaScript or Python source for the corresponding runner to interpret. The runners are themselves WebAssembly components.

| Tier | You upload | Needs a toolchain | Who runs it |
|---|---|---|---|
| Component | a `.wasm` built for `wasm32-wasip2` | yes | the component itself |
| JavaScript | a `.js` source file | no | the shared QuickJS runner |
| Python | a `.py` source file | no | the shared monty runner |

The upload names its language with the `Content-Type` header (`text/javascript`, `text/x-python`, or `application/wasm` for a component). On `POST /act/modules` a `?lang=` query parameter takes precedence over the header. A server accepts only the languages in `service.acceptedSourceLanguages` in [discovery](discovery.md). A language the server does not offer returns `415 unsupported-language`. So does a `POST /act/modules` that names no language in either place. A `PUT` to `…:verb/code` without a `Content-Type` is read as a component.

## Components

Any language that compiles to a WASI 0.2 component can write a verb. Rust is the reference path, with an SDK crate (`sdk/rust/`) that hides the binding boilerplate. The component targets a WIT world, and that world is its capability list. The host rejects imports outside the offered interfaces at upload. Components get the full capability surface with per-verb enforcement, and they handle binary input and output. See [Write verbs in Rust](../guides/rust.md).

## JavaScript

A JavaScript verb defines `function invoke(input)`. The host stores the source and, on each request, passes it with the request input to one trusted QuickJS runner component. The host doesn't compile a separate WebAssembly component for each script.

The runner exposes host capabilities through global functions and objects.

- Call `log`, `apiRoot`, `compose` and `publish` directly. `composeLimited` is `compose` with [a limit on the call](../guides/composition.md#limit-one-call).
- Use `obj` for object data (`get`, `getBytes`, `getBytesAt`, `set`, `getAt`, `getManyAt`, `setAt`, `setAtIf`, `updateAt`, `updateAtIf`, `remove`, `removeAt`, `removeAtIf`, `delete`, `deleteAt`, `removeBytes`, `removeBytesAt`, `query`, `querySelect`, `path`, `shape`, `shapeAt`, `setSubject`, `setSubjectAt`). On a pairwise host, the last two methods need the caller's consent outside the owner's own chain. See [Authentication](../guides/authentication.md#what-a-verb-sees-of-the-caller).
- Use `llm` (`complete`) for text generation and `caller` for identity (`subject`, `isAnonymous`, `roles`, `scopes`, `groups`, `claim`, `actor`, `invoker`, `subjectKind`).

The runner also provides a subset of web APIs (`TextEncoder`, `TextDecoder`, `URL`, `URLSearchParams`, `structuredClone`, `crypto`, `navigator`, `reportError` and `self`; the [guide](../guides/javascript.md) lists each name and what it leaves out).

The runner caps its heap at 24 MiB and its stack at 192 KiB, below the host limits, and declares a 160 MiB linear-memory maximum. A script that recurses without end, or allocates past the heap, exhausts memory and the request fails with `507` and `restact_code: memory-limit`; the host is unaffected. A source that does not parse is rejected at upload with `422`. See [Write verbs in JavaScript](../guides/javascript.md).

## Python

A Python verb defines `def invoke(input)`. It is interpreted by monty, a Python interpreter written in Rust, embedded in a runner component. monty implements a subset of the language, and the runner narrows it further:

- `log`, `api_root`, `compose`, `compose_limited` and `publish` are functions. `obj`, `llm` and `caller` are host-provided objects in snake_case: `obj.get`, `get_bytes`, `get_bytes_at`, `set`, `get_at`, `get_many_at`, `set_at`, `remove`, `remove_at`, `remove_at_if`, `delete`, `delete_at`, `remove_bytes`, `remove_bytes_at`, `shape`, `shape_at`, `set_at_if`, `update_at`, `update_at_if`, `path`, `query`, `query_select`, `set_subject`, `set_subject_at`, `llm.complete` and `caller.subject`, `is_anonymous`, `roles`, `scopes`, `groups`, `claim`, `actor`, `invoker`, `subject_kind`. `obj.query` takes keyword arguments and returns a page object, with the same fields as the JavaScript page in snake_case.
- Input is a `str`. Return a string, or a dict or list that is serialised as JSON; `None` gives an empty body.

The pinned runner supports the following subset.

- Works: functions, lambdas, default arguments, `*args` and `**kwargs` parameters, decorators, `global` and `nonlocal`, comprehensions (list, dict, set) and generator expressions, f-strings with format specs and `!r`, `try`/`except`/`else`/`finally`, `raise ... from`, `assert`, the walrus operator, type annotations, slicing, big integers, and `async def` with `await`, `asyncio.run` and `asyncio.gather`.
- Also works: `class` definitions, `%` formatting and `str.format`.
- Rejected at upload with `422 invalid-source`: generator functions (`yield`) and other unsupported statements such as `del`, class inheritance and `async for`/`async with`. `match` statements and dataclass `field` work.
- Imports: `json`, `re`, `math`, `sys`, `typing`, `asyncio`, `collections`, `itertools`, `functools`, `datetime`, `time` (the host's wall clock), `random` (seeded from host entropy unless the script seeds it), `hashlib` (digests, not `file_digest` or `scrypt`), `csv`, `bisect`, `tomllib`, `decimal` and the string functions of `os.path` work. Sleep (`time.sleep`), `os.urandom`, `open`, directory listing, `os.path` existence and stat checks, path resolution (`os.path.realpath`) and environment reads fail with `script-error: unsupported operation (os/filesystem)`. Other modules, for example `socket` and `subprocess`, fail with a catchable `ModuleNotFoundError`. There are no third-party packages.
- `eval()` and `exec()` run inside the same sandbox, with the script's own names and limits. Never pass caller input to them: the code would run with the verb's authority, including `runs_as=owner`.
- Exceptions: you can catch builtin exceptions, including `RecursionError`. An uncaught one returns `422 script-error`.
- Limits: recursion is capped at 1000 frames and the heap at 24 MiB. Exceeding the heap raises `MemoryError`, which an uncaught script returns as `422 script-error`; a verb deployed with a lower `mem_mb` gets `507` first.

A source that does not parse is rejected at upload with `422`. See [Write verbs in Python](../guides/python.md).

## Shared properties of the script tiers

- Input arrives as text. A string output passes through, an object or list is serialised as JSON, and a JavaScript `Uint8Array` or `ArrayBuffer` or a Python `bytes` is sent as raw bytes. A script can read a stored binary value up to 6 MiB with `obj.getBytes()` (JavaScript) or `obj.get_bytes()` (Python). For anything larger, or for heavy transforms of the bytes, use a compiled verb.
- An uncaught error becomes a `script-error`. Its message and position go only to a caller who may replace the verb's code ([Errors](../reference/errors.md#a-failed-verbs-runtime-message)). A failed lifecycle hook, schedule or subscription firing also writes them to the host's log. Do not put secrets in error messages.
- The script is parsed on each invocation. Keep scripts small.
- Both runners are part of the trusted computing base. Every script verb shares one runner, so capability checks happen in the host at run time, not through a per-verb import list. See the [Security model](../architecture/security-model.md).
- A runner is optional. A server started without one omits that language from discovery.

## Choosing a tier

For filters and small data transformations, start with JavaScript or Python. You can upload with `curl` and edit in place. Choose a compiled component for binary input, libraries the runners lack or precise control over imports. Scripts and components can call each other through `compose` without knowing which language the other verb uses.

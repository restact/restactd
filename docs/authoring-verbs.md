# Authoring verbs

For your first verb, follow the [JavaScript](guides/javascript.md), [Python](guides/python.md)
or [Rust SDK](guides/rust.md) guide. This reference covers the entry points, host interfaces
and deployment options for all three languages.

| I want to | Where to look |
|---|---|
| Write a script | [JavaScript](#javascript-server-side-no-toolchain), [Python](#python-server-side-no-toolchain) and [host errors](#distinguishing-host-errors-both-scripting-tiers) |
| Build a WebAssembly component | [Choose a WIT world](#the-worlds) and [use Rust without the SDK](#authoring-in-rust-without-the-sdk) |
| Work with stored data | [Read and write objects](#acting-on-object-data) and [handle write restrictions](#when-the-caller-scopes-your-writes) |
| Identify a user or call another verb | [Caller identity](#reading-the-caller-identity) and [composition](#composition) |
| Set status, headers or redirects | [HTTP verbs](#http-verbs-status-header-fields-and-redirects) |
| Publish a verb | [Deployment gotchas](#deployment-gotchas), [upload options](http-api.md#deploy-a-verb) and [OpenAPI](#describing-a-verb-openapi) |

## Concepts you need first

- Invoke a *function* with `GET`. It can read data but cannot change it. Respect the response's
  cache headers. Invoke an *action* with `POST` when a call may change state. Set `kind`
  to `function` or `action` when you deploy a route. The host requires an explicit kind and
  enforces the corresponding HTTP method.
- For a compiled verb, the component's imports determine which host interfaces the code can use.
  JavaScript and Python share runner components. The host checks each script's own grants,
  declared calls and permissions when it runs.
- By default a verb acts as its caller. With `runs_as=owner`, the host checks the caller's
  permission to invoke the verb, then uses the owner's subject alone for the verb's work.
  See [Identity and authority](concepts/identity-and-authority.md#running-as-the-owner).
- A verb that runs past its wall-clock limit ends with `504` `timeout`, whether it then returns a result or an
  error. A host call the verb starts after the limit
  takes no effect: a write to another object, a `publish`, an `llm.complete` and a `compose` are refused, and a
  `set` or `remove` on the bound object is dropped with the timeout. A refused call ends the verb, so it cannot be
  caught and answered.

See [The model in one page](concepts/overview.md) for the full model.

## The worlds

A WebAssembly Interface Types (WIT) world describes the interfaces available to a `wasm32-wasip2` component. Choose the
smallest world in [`rest-act:plugin@0.1.0`](../wit/) that covers what your component needs.
For scripts, the runner chooses the world.

| World | Imports | Use it for |
|---|---|---|
| `plugin` | `host` (structured `log`, `api-root`) | Compute a result from the input alone. |
| `plugin-compose` | `host` + gated `compose` | A verb that invokes other verbs. |
| `plugin-identity` | `host` + ambient `identity` | A verb that reads its caller. |
| `plugin-object` | `host` + gated `object` (+ ambient `identity`) | A verb that reads and writes its object's data. |
| `plugin-object-compose` | `host` + `object` + `compose` (+ ambient `identity`) | Data access and composition. |
| `plugin-object-event` | `plugin-object` + gated `event` | A data verb that also publishes events. |
| `plugin-object-compose-event` | `plugin-object-compose` + gated `event` | Data access, composition and events. |
| `plugin-llm` | `plugin` + gated `llm` | A verb that makes bounded model completions through a configured connector. |
| `plugin-object-llm` | `plugin-object` + gated `llm` | A data verb that also makes model completions. |
| `plugin-object-compose-event-llm` | `plugin-object-compose-event` + gated `llm` | Every capability except HTTP verbs. The reference host binds the HTTP superset, which includes this world, so a verb built against any narrower world still links. |
| `plugin-http-handler` | `plugin` + gated `request` and `response` | An [HTTP verb](#http-verbs-status-header-fields-and-redirects) with no other capability. |
| `plugin-object-http-handler` | `plugin-object` + `request` and `response` | An HTTP verb that reads and writes its object's data. |
| `plugin-object-compose-event-http-handler` | `plugin-object-compose-event` + `request` and `response` | An HTTP verb with data access, composition and events. |
| `plugin-object-compose-event-llm-http-handler` | `plugin-object-compose-event-llm` + `request` and `response` | Every capability. The superset the reference host binds and the script runners import. |

No world offers `wasi:sockets`, and `wasi:filesystem` provides no directories. An import is
necessary to use an interface, but the deployer can withhold a grant. For example, even a
component that imports `compose` needs the grant and a declared target in `calls`.
A script's [discovery entry](http-api.md#discovery) lists its effective capabilities. The
shared runner imports more interfaces than any one script may need. On the first deployment,
`object` and `compose` are
granted unless the deploy says `object=deny` or `compose=deny`; `event`, `llm` and `webhook` are
granted only with `event=allow`, `llm=allow` or `webhook=allow`
([capability grants](http-api.md#deploy-a-verb)). The deploy response names each one that was
withheld because its flag was left out. On later deployments, omitting a flag keeps
the previous decision. A newly declared capability gets the first-deployment default.

Inspect the contract with `wasm-tools`, which [`scripts/bootstrap.sh`](start/install.md#optional-pieces) installs.

```sh
wasm-tools component wit wit/
```

## Authoring in Rust without the SDK

To work with the bindings directly, use
[`cargo-component`](https://github.com/bytecodealliance/cargo-component).
It generates the `wit-bindgen` bindings for the world you choose. These two
examples show how to use them.

- [`examples/word-count`](../examples/word-count) is a pure function on the minimal `plugin`
  world (`GET /…:wordCount`, cacheable, only `host.log`).
- [`examples/summarize`](../examples/summarize) is a side-effecting action on `plugin-compose`
  that composes `word-count` (`POST /…:summarize`).

> [!TIP]
> Prefer the SDK for new verbs. The [`restact-sdk`](../sdk/rust) crate wraps all of the
> below: a verb becomes a `cdylib` depending on `restact-sdk`, a `Verb` impl, and one `export_verb!`
> line, with no hand-managed `bindings` module, and it builds with plain `cargo build --target
> wasm32-wasip2` (no `cargo-component`). The world is chosen by Cargo feature (`compose`/`object`), so
> the capability manifest stays exact. See [Write verbs in Rust](guides/rust.md) and
> [`examples/word-count-sdk`](../examples/word-count-sdk) / [`examples/summarize-sdk`](../examples/summarize-sdk).
> The sections below show the underlying raw `bindings` path, which the SDK is a thin wrapper over.

### 1. Crate setup

Build the verb as a `cdylib` and select its world in `Cargo.toml`. The relative
path below assumes the same directory layout as the examples in this repository.

```toml
[dependencies]
wit-bindgen-rt = { version = "0.44", features = ["bitflags"] }

[lib]
crate-type = ["cdylib"]

[package.metadata.component.target]
path  = "../../wit"
world = "plugin"          # or "plugin-compose" to compose other verbs
```

> [!TIP]
> The `examples/` and `sdk/` crates are outside the root Cargo workspace, because they build for a
> different target with a different tool.

### 2. Implement the `Guest` trait

The word counter receives bytes. It checks that the input is UTF-8, counts
words separated by whitespace and returns the count as text.

```rust
mod bindings;
use bindings::rest_act::plugin::host::{log, LogLevel};
use bindings::{Guest, InvocationError, Payload};

struct Component;

impl Guest for Component {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        let text = String::from_utf8(input).map_err(|_| InvocationError {
            code: "invalid-input".into(),
            message: "not UTF-8".into(),
        })?;
        log(LogLevel::Debug, "counting");
        Ok(text.split_whitespace().count().to_string().into_bytes())
    }
}

bindings::export!(Component with_types_in bindings);
```

The contract is `invoke(payload) -> result<payload, invocation-error>`. The payload is
opaque bytes (`list<u8>`); encoding is an HTTP-layer concern. An `invocation-error` carries a
stable machine `code` and a human-readable `message`, which the host maps onto an HTTP status +
RFC 9457 Problem Details response. The code is a lower-kebab-case token of at most 64 bytes; any
other code is reported as `invalid-input`. A verb may raise `invalid-input`, `forbidden`,
`not-found` and `conflict`, and any code of its own. A verb that returns another code the host
reserves (`unauthorized`, `quota`, `cpu-budget`, an `egress-*` code, and so on) is answered `422`
`invalid-input` with the attempted code in the detail, and no host header: only the host attests
those. A code the host raised in the same request, such as a refusal from a call the verb made and
passed up, keeps its status.

The record has no field for structured error detail, such as a list of field errors. A verb that needs to
return one declares itself an HTTP verb and answers `400` or `422` with a JSON body it designs
([Shape the response](#shape-the-response)); it cannot use `application/problem+json` there.

### 3. Build and deploy

Run the build in the word count example's directory. The upload assumes
a fresh local server on port 8080 with authentication off. Keep it on
loopback. If your server uses strict binding, create the docs object first.

```sh
cargo component build --release
# component lands in target/wasm32-wasip1/release/<crate>.wasm

curl -X POST -H 'Content-Type: application/wasm' --data-binary @target/wasm32-wasip1/release/word_count.wasm \
  'localhost:8080/act/modules?verb=docs:wordCount&kind=function'        # -> 201
```

Or upload as a verb property after the route exists:

```sh
curl -X PUT -H 'Content-Type: application/wasm' \
  --data-binary @path/to/verb.wasm  localhost:8080/act/docs:wordCount/code   # -> 204
```

See [HTTP API → Management plane](http-api.md#management-plane) for the full deploy surface
(`code`/`policy`/`meta`, replace, delete).

## Acting on object data

A function can read stored data. Use an action if you also need to write it.
In Rust, choose a world such as `plugin-object` and import the `object` interface.
In JavaScript and Python, use `obj`. Both require the object grant.

The host evaluates each operation as the principal the verb runs as, usually the caller.
A `runs_as=owner` verb uses the owner's permissions instead. The same object policies and
property ACLs apply as on the [data plane](http-api.md#data-plane-the-noun).

```rust
use bindings::rest_act::plugin::object;

// inside invoke():
let doc = object::get("document");                 // Option<PropertyValue>: Text(s) for a string, Json(t) otherwise
object::set("views", &object::PropertyValue::Json((n + 1).to_string()))  // Result<_, error>: write this.views (a number)
    .map_err(|e| InvocationError { code: e.code, message: e.message })?;
```

An object path a verb names is never percent-decoded, so `%2e%2e` there is an ordinary name, while a `.` or `..` segment is refused like an `@` segment.

- `get(name)` returns the property's value, or `None` if it is absent or the caller may not read
  it. A read-denied property is indistinguishable from an absent one.
  A declared `inherit` property the object does not store returns the nearest ancestor's value
  that the caller could read on that ancestor directly, else the declared default. This applies
  only to an object that exists, meaning one holding stored data of its own: on an absent object
  `get` returns `None` with no inherited value and no default, as `get-at` does. After the verb's
  own `set` or successful `set-at-if` on the object in the same invocation, the object counts as existing. `get` sees the call's
  own earlier writes: an inherited value reflects a write to the ancestor that holds it, even one
  still held, and after a successful `set-at-if` or `update-at-if` on the bound object's own path `get` returns the new
  value, which replaces an earlier `set` or `remove` of that name by this call. In a verb that runs as
  its caller, the host loads the inherited values the verb declares before it runs. When those the caller
  may read take more than 32 MiB once parsed together, it loads none and each `get` resolves its own
  value; the verb is not refused. Such a verb keeps at most 32 MiB of inherited values for repeated gets:
  one that does not fit is returned and resolved again by the next `get`, so repeated gets may then see a
  concurrent write. Where the object's readers come from an object above it, the first `get` its policy allows
  compares the loaded object with the store. A property that changed since the call loaded it is read from the
  store from then on, so `get` of it may see a concurrent write. An object that did not exist when the call
  began is read from the store too when another call stored it before the verb's first `get`. When it is stored after
  a `get` compared, `get` of a property the object stores itself keeps answering nothing. While
  nothing is stored there, the call reads the object as its creator. Once the verb wrote to the object, any change found
  when the call compares sends every property the verb did not write to the store. It compares at the first
  such `get`, before or after the write, and again only where a read rule names a property the verb wrote. A value
  read from the store is judged by the object as stored, with the verb's own writes on it for as long as the stored object would accept them from the caller. The caps on an object's
  size, on its number of properties and on storage are checked when the writes are saved, not at that read. The
  object's `$policy` and `$owner` always come from the store there. A `runs_as=owner` verb, a verb it composes, a hook, and a schedule or subscription
  firing read an inherited value each time they ask, so repeated gets may see a concurrent write. See
  [Inherited values](guides/object-data.md#inherited-values).
- `set(name, value)` writes it, or returns an error on a write-ACL denial (`forbidden`), when
  a write-once (`final`) property is already set (`property-final`), or `not-found` when the
  object exists but the caller may not read it. A creation the host refuses fails here, at the call.
  A verb called at the service root (`/act/:name`) has no object, so `set`, `remove` and `set-subject` answer `forbidden`, except for a
  `shared`-scoped name.
  For an object the caller may neither read nor write, it answers as on an absent object: a creation refusal
  (`object-too-large`, then `quota` at the object limit, then `ancestor-claim`), else `not-found`. A held write that
  breaks the size limit and another creation limit is refused for its size. Writes
  to the bound object are held until the verb returns and dropped if it fails. `set`, `set-at`, `set-at-if`, `update-at` and `update-at-if`
  refuse a name starting with `$` or `@` with `forbidden`, and a path, property name or value
  containing U+0000, or a path over 1024 bytes, with `invalid-input` before anything is buffered.
  A write that would create an object with more than 32 path segments is `invalid-input` too, as
  from every other way of creating one, and so is one whose path holds a control, format or blank character or a
  segment that starts or ends with a space.
- `get-at(path, name)` reads a property of another object, such as an ancestor on the
  inheritance chain, gated by that object's read ACL. Given the bound object's own concrete path
  (what `path()` returns), a name this invocation wrote or removed answers from its own buffer, as `get`
  does and under the same read gate, and every other name is a fresh read of the stored object, so a
  `set-at-if` or `update-at-if` retry loop on `path()` sees what other writers committed. A name the call wrote keeps
  reading the buffered value until a `set-at-if` or `update-at-if` of it succeeds, so such a loop converges only for names
  the call has not written. The
  exception: while the call is creating the object and the store does not hold it yet, an inherited member
  reads as `get` does, so a swap on it cannot match until the object is stored. Any other path reads the
  stored object, except that under `atomic-invocation` and in an HTTP verb it reads back the writes this
  call still holds for it. An inherited value reflects the call's writes to the ancestor that holds it,
  and none is taken from an object the call deleted, but a child of the bound object does not see the bound
  object's own `set` or `remove` while it is still held, and after a held `delete()` a `set-at-if` on a child still
  compares the deleted holder's value, so swap before the delete. A property that is absent or not readable
  returns `None`; an inherited value that alone is over the bound for one read ends the invocation with
  `507` `memory-limit`; a store fault while reading it ends the invocation with `503`, as it does for
  `get`, `shape` and `shape-at` (including the listing of an object's children) and for the load of the
  bound object before the verb runs.
- `set-at(path, name, value)` writes a property on another object. The host checks the same
  permissions as for `PUT /act/<path>`. Each `set-at` commits immediately unless the host uses
  `atomic-invocation` or the verb is an HTTP verb, in which case the host buffers it. Buffering does not prevent lost updates: two
  overlapping calls that read and write the same `instance` property can both succeed, and one update is lost
  ([a pattern that prevents it](guides/object-data.md#make-an-invocation-atomic)). A write that has committed stays when an
  embedding application's [site check](building-applications.md#what-is-checked-and-what-you-can-skip) refuses the action's answer.
- `update-at(path, name, value)` (feature `object-update`) is `set-at` that never creates: `not-found` when no object is stored at
  `path`, or when the one stored is one the caller may neither write nor read. An object the call created exists; one it deleted does not.
  It commits where `set-at` does, and on the bound object's own path it is held like `set`. A held write is checked again at the commit:
  if the object is gone, the invocation fails with `conflict` (`409`) and none of its held writes is stored. A `shared`-scoped name of the
  bound object is written without the check.
- `update-at-if(path, name, value, expected, compare)` (feature `object-update`) writes `name` only if an object is stored at `path` and
  its property `compare` (`name` when none) equals `expected` (`none` means not set): `not-found` for an absent object,
  `precondition-failed` for a differing value, and also, without comparing, for a property the caller may not read. It tests committed
  state and commits at the call, as `set-at-if` does, and is refused with `unsupported-consistency` under `atomic-invocation` and in an
  HTTP verb. A reserved or `shared`-scoped name in `name` or `compare` is `forbidden`. Neither update publishes `onCreate`.
  See [Write only to an object that exists](guides/object-data.md#write-only-to-an-object-that-exists).
- `remove(name)` removes a property of the bound object and `remove-at(path, name)` removes one
  from another object (feature `object-remove`). Each is authorized exactly as the matching
  `set` or `set-at`. Removing a property that is not
  set succeeds. A `final` property that is set returns `property-final`, and `remove-at` returns
  `not-found` when no object is stored at `path`. `remove` gives `not-found` when the bound object holds no data.
  One call can hold removals of at most 1,024 distinct properties of one object, with 1 MiB of names in all; past that a held removal returns `object-too-large`. `remove` is held until the verb returns, and
  `remove-at` commits when it is called (buffered under `atomic-invocation`, and in an HTTP verb always).
- `delete()` and `delete-at(path)` delete the bound object or another object (feature `object-delete`; JavaScript `obj.delete()` and
  `obj.deleteAt(path)`, Python `obj.delete()` and `obj.delete_at(path)`, the SDK's `object::delete` and `object::delete_at`;
  actions only, a `function` gets `forbidden-side-effect`). A delete is authorized and refused exactly as a data-plane `DELETE` of that
  object by the principal the verb runs as: `not-found` where nothing is stored (and for a caller who may not read it), `forbidden`
  without the `delete` list's authority, over an `@` segment, and `409` `governing-anchor` where a marked
  anchor still governs a stored object below it. A verb never removes a verb: under strict object binding a delete of an object that a
  definition is anchored to is refused `object-binding` (`409`), whatever the caller's authority over that verb, and nothing is deleted.
  Where it is not refused, it also clears the `shared` values that removed verbs left at the object's path and at the `{id}` patterns directly anchored at it.
  Under `implicit` binding the delete leaves verbs as the data plane does. `delete()` is held until the verb returns, but is decided at
  the call too, so the verb can handle the refusal; a refusal at commit fails the invocation and commits none of its writes.
  `delete-at` commits at the call, or joins the write set under `atomic-invocation` and in an HTTP verb. After a delete, `get`, `get-at`,
  `get-bytes` and `get-bytes-at` of that path answer as for a free path in the same invocation (`shape`, `shape-at`, `query` and `query-select` read
  committed state), a write to it answers `conflict` (`409`), and an `update-at`, an `update-at-if`, a second delete or a removal answers `not-found`; the verb cannot
  re-create the object in the same invocation. A committed delete fires `onDelete` and publishes its event as a data-plane delete does. A
  write that the commit refuses ends the call with the code the same write gets when it is made, with or without a delete: `403` `forbidden`,
  `409` `property-final`, `413` `object-too-large` and so on. None of the call's held writes commit, and a held delete deletes nothing.
- `remove-bytes()` and `remove-bytes-at(path)` remove an object's binary value and nothing else (feature `object-binary-write`; JavaScript
  `obj.removeBytes()` / `obj.removeBytesAt(path)`, Python `obj.remove_bytes()` / `obj.remove_bytes_at(path)`, the script tiers included).
  They are authorized as `set-bytes` is, answer `not-found` where no object is stored, and succeed without writing, firing or stamping
  anything where it holds no binary value. An effective removal fires `onChange` and releases the blob and its storage quota.
  `remove-bytes` commits with the verb's own writes, and `remove-bytes-at` commits as `set-at` does.
- `shape()` and `shape-at(path)` return an object's shape, `{ properties, children, verbs }`: the
  readable property names, the readable direct child paths and the verb names the caller's discovery listing would show. `shape()` and
  `shape-at` reflect committed state, so a write this call still holds is not visible yet.
  A call examines at most the first 10,000 direct children in path order, readable or not, and lists the readable
  ones among them, so the bound counts children the caller cannot read. Use `obj.query` to see them all.
  A call still running past the invocation's wall-clock limit ends it with `timeout`, as any overrun does.
- `query` reads a page of objects under a path prefix. It reads committed state only: a write this call still holds does not change how a row matches, orders or reads, an object it would create has no row, and `get` or `get-at` reads it back. A non-empty prefix must end in `/`, as the `GET /act` listing prefix does; any other prefix, or one no object path can begin with, fails the invocation with `invalid-input` (`422` for a verb call) before anything is read. A verb without the `object` grant still gets an empty page. A page may be shorter than `limit`, even empty, and still carry a cursor, so go on until there is no cursor. A call still running past the invocation's wall-clock limit ends it with
  `timeout`, as any overrun does, and that stop returns no partial page.
- `query-select` (feature `verb-object-query-select`) is `query` with a list of property names: each row carries only those. The rows,
  their order, the bounds and the refusals are those of `query`, and `order-by` and `predicate` may name a property that is not selected.
  A name that is unset, unreadable or reserved is left out without an error, an empty list gives no properties, more than 1,024 names are
  `invalid-input`, and a cursor is not bound to the selection. See [Return only some properties](guides/object-data.md#return-only-some-properties).
- `get-bytes()` and `get-bytes-at(path)` read an object's binary value: the
  `(content-type, bytes)` of its content-addressed blob, or `None`, with the same read gate as
  `get`. The host advertises them as the `object-binary` feature, and the SDK exposes
  `object::get_bytes()`. Because a verb's output is already binary, this suits read-time media
  transforms: an `avatar:get` accessor reads the stored image, transforms it and returns the new
  bytes. Compiled verbs and both script tiers can read binary values; a script read is capped at
  a quarter of the script heap (6 MiB). A store fault ends the invocation with `503`, and a dangling
  or corrupt blob reference with `500`; neither reads as `None`.
- `set-bytes(content-type, data)` and `set-bytes-at(path, content-type, data)` write an object's binary
  value (feature `object-binary-write`; compiled verbs only, the script tiers can read and remove but not write).
  Each is authorized as a binary `PUT` of that object by the principal the verb runs as would be.
  The SDK exposes them as `object::set_bytes` and `object::set_bytes_at`.
  As with `set-at`, `set-bytes-at` writes only where that principal could have written directly. A JSON media type or a malformed one
  fails `invalid-input`, a value over the size cap, or a write that would take the object over a per-object cap, `object-too-large`, a write over the storage quota
  `quota`, and a refused write `forbidden`; a `function` verb gets `forbidden-side-effect`. The
  object's properties are left as they are. `set-bytes` commits with the verb's own writes, and
  `set-bytes-at` commits as `set-at` does. A later `get-bytes` in the same invocation sees the staged
  value. The full rules are in the
  [HTTP API](http-api.md#binary-object-values).

A [data property](http-api.md#verb-properties) may be `instance`-scoped (one value per concrete
object, the default) or `shared` (one value on the definition ancestor). A declaration can also
set `final` to make a property write-once and restrict reads and writes with an ACL. When another verb declares the
same name for the same objects, the save can be refused ([Overlapping declarations](http-api.md#overlapping-declarations)).
A declaration that is `shared` or not readable by `public` cannot be left out, or removed with its verb, while objects it
may cover are stored ([Keeping a closed data property](http-api.md#keeping-a-closed-data-property)).

A declaration can change while a verb runs. From then on `get` reads the property from the store again and follows the
new declaration, unless the call wrote it and it is still kept where the call wrote it. If the property has become `shared`, `get` answers the stored shared value,
not the object's own, and a `set` or `remove` follows the new declaration.

Two kinds of write are then refused with `unavailable`, at the latest when the call commits
([Store failures at commit](http-api.md#store-failures-at-commit)):

- a write that the call made to the property before its value moved: between `instance` and `shared`, or from one
  definition's shared value to another's;
- a value that the call writes to the property, before or after the change, when its declaration was removed and none
  applies any more. A removal of the property is not refused.

This holds for the object the verb is bound to and for writes to other objects that the call holds until its end. A write
to another object that is stored at once follows the declarations it finds.

A `set-at-if` or `update-at-if` can compare a value that the object does not store itself, such as an inherited one. When
that property's declaration changes during the comparison, the verb gets `unavailable`, not `precondition-failed`, and
nothing is stored. Try it again a few times at most: once the declaration is removed, every try can fail until the call
ends.

Under `RESTACT_ISOLATION=process` a call keeps the declarations it started with until it ends, for its reads and for its
commit. On PostgreSQL there is one exception: before a `shared` value is stored, the server reads from the database
whether it is still declared.

### A refused write of a declared property ends the call

A write or removal that a declared property's `acl` (`forbidden`) or `final` (`property-final`) refuses ends
the verb's call, on every tier and also when the verb catches the error:

- The verb still receives the error and may finish, but the call answers with that refusal, whatever the
  verb returns or throws. The first such refusal is the answer.
- Every later write, `compose` and `publish` of the call is refused with the same error.
- The writes the call still held are dropped, with their events and lifecycle hooks.
- A trap, a timeout or a resource limit after the refusal still decides the answer.
- The rule is checked again when the call's held writes commit. If another call set the `final` property or changed a
  property the `acl` names in the meantime, the call answers with the same refusal and none of its held writes commit
  ([Store failures at commit](http-api.md#store-failures-at-commit)).
- Only the verb whose write was refused ends. A verb that composed it receives the refusal as an ordinary error,
  may catch it and keeps its own writes.

A write to another object that already committed stays. At the default `conditional` level `set-at`, `remove-at`,
`set-at-if`, `update-at`, `update-at-if`, `set-bytes-at` and `delete-at` commit when they are called, so one made before the refusal is not
undone. Under `atomic-invocation`, and in an HTTP verb, those writes are held and dropped too.

Other refusals stay the verb's to handle: the object's own policy, a reserved name, the caller's write scope, a size
limit, a failed compare-and-swap, and the `not-found` that a caller gets for an object it may not read. When such a
refusal comes only at the commit, because another call changed the object in the meantime, the verb has returned and the
call answers with it ([Store failures at commit](http-api.md#store-failures-at-commit)). To avoid the
refusal, read a `final` property before you write it.

For a working example, [`render-html`](../examples/render-html) reads Markdown
from `this.document` and returns HTML. You can store the Markdown through the
[data plane](http-api.md#data-plane-the-noun) with `PUT /act/<obj>` or from
another verb with `set`.

## Reading the caller (identity)

The read-only `identity` interface describes the principal the host uses for authorization.
For example, `subject()` identifies the owner inside a `runs_as=owner` verb. To identify
the original caller across that switch, deploy with `invoker=1` and use `invoker()`
([Who started the call](#who-started-the-call)).
In Rust, choose `plugin-identity` or an object world.

```rust
use bindings::rest_act::plugin::identity;

// inside invoke():
let who   = identity::subject().unwrap_or_else(|| "anonymous".into());  // Option<String>
let signed_in = !identity::is_anonymous();
let roles = identity::roles();                                          // Vec<String>
let dept  = identity::claim("dept");                                    // Option<String>; none unless the operator lists "dept"
let form  = identity::subject_kind();                                   // SubjectForm::Pairwise (default) or Real
```

Reading the current identity needs no capability grant. Use the subject to key per-user data,
for example `object::set("lastEditor", &object::PropertyValue::Text(who.clone()))`.
Anonymous callers have no subject and empty roles, scopes and claims.

By default, `subject()` and `invoker()` return **pairwise** identifiers. The same user gets
a stable identifier across verbs owned by Alice and a different one across verbs owned by Bob.
`subject-kind()` reports `pairwise` or `real`. The host always advertises `identity-subject-kind`
and advertises `identity-real` only when the operator enables real identities.

In pairwise mode, `claim()` returns only claims the operator lists. When a delegation bounds the
call, `actor()` returns `delegated` in pairwise mode and the actor's ID in real mode. Without a
delegation it returns no value. Native verbs see the same values. Server code can also use
the `real_*` accessors of `NativeCtx` and the raw `header()`.

To record the real subject for a `prop:` matcher, use `object::set_subject(name)` or
`object::set_subject_at(path, name)` in Rust (feature `object-set-subject`). The call stores
the subject of the principal the verb runs as. It returns no subject, but anyone with read
access to the property can then read the real value.

The property may also hold a list of names, and `prop:` then admits everyone on it. No verb changes such a list where the
object's own `$policy` names the property: every write or removal of it, or a write that would put a list there, is
`forbidden`, whoever calls the verb. A client changes the list with a `PUT` of the object.

- An anonymous principal has no subject to store: the call is refused, and for an object the caller may not read it
  answers as for an absent one.
- On a pairwise host, the caller needs the `identity:disclose` scope on a non-delegated
  credential unless the verb is running on its owner's own call chain.
- That chain starts when an owner invokes their own verb directly, when a hook runs as its
  deployer or when a verb switches to `runs_as=owner`. It continues through calls to other
  verbs owned by the same principal. A third party calling your verb from their own code
  does not start your chain just because you invoked their code.

### Who started the call

`invoker()` names the principal for whom the whole call tree runs: the caller of its first verb, or the
owner of the hook, schedule or subscription that started it. It is the one function of this interface
that can end your verb.

- Deploy the verb with `invoker=1`. Without it the call ends the verb with `403` `forbidden`. Discovery shows
  the grant to your callers.
- No value means that nobody is signed in, and nothing else. A verb that keeps a list of blocked people
  has to decide what it does then.
- `caller.invoker()` answers only if every verb on the way to yours belongs to the person who started the call,
  to the owner of the verb it calls, or to an account listed in `invokerVia` in that verb's policy, and runs code
  its owner saved. Otherwise the call ends with `403`. For the verb that calls yours, that owner is you and the list
  is your verb's. This holds for a verb that runs as its caller as much as for one that runs
  as its owner: where somebody else's code chose the call, the person who started it may not know about yours.

Each step on the way is judged by the policy of the verb it calls, both for the account the calling verb runs as
and for the account that owns it, and a refused step holds for everything below it. An account you list decides
with its own lists which other accounts may call its verbs, so you accept those too. A server's native verb counts
by the account it runs as alone.

An owner counts only for code saved with their own full credential:

- Code that somebody else saved under a `write` grant, and the code of a verb an operator moved to a new owner,
  counts for nobody until the owner saves it again.
- A save by an agent counts in the verbs of the person it acts for, and only when that person started the call.
- When the refusal is about unsaved code, the error says so. It ends when the owner saves the code again with
  their own credential.
- A seeded verb counts as `anonymous`'s code, and so does one deployed while the server ran without
  authentication. To accept it, list `sub:anonymous` in `invokerVia`.

An action that runs as its owner and does something a person has to have asked for is deployed with `invoker=1`
and calls `invoker()` before anything else, even if it has no use for the name. A verb that never asks can be
composed by any verb whose caller its `execute` list admits.

The answer does not say that the person meant it. A page that holds their token, an agent that read a hostile
text and a link to a function all send the request the person would send. Ask for a confirmation in the client
before an action that cannot be undone.

For example, a site asks a hook of each member whether a visitor may enter, from a `runs_as=owner` verb.
The member's hook is deployed with `runs_as=owner` and `invoker=1`, so it reads the member's own list whoever
calls it:

```js
function invoke(input) {
  const visitor = caller.invoker();
  if (visitor === undefined) return "no";           // not signed in
  const blocked = obj.get("blocked") ?? [];         // identifiers this hook stored earlier
  return blocked.includes(visitor) ? "no" : "yes";
}
```

The member lets the site's account call the hook, and lets it call for others:

```sh
echo '{"execute":["sub:site"],"invokerVia":["sub:site"]}' |
  restact put mel/room:accept/policy --content-type application/json
```

Without `invokerVia` every call from the site ends with `403`, so a forgotten entry shows at once and
lets nobody in. List only accounts you trust: the entry covers every verb of the account, whoever it runs as,
those it has now and those it adds later. The account's code counts once it saved it with its own credential.
The verb cannot catch the refusal, so ask for the name before you write anything. A verb that composed yours
gets an ordinary `forbidden` error.

#### Answer less instead of failing

A verb cannot catch its own refused read. The verb that composed it can. To answer with less where the name is
not available, put the read in a small verb of your own with `invoker=1`, and compose it in a `try`/`catch`.

Both verbs are bound to an object `board` that holds an `entries` list. `board:mine` runs as its owner and returns
the entries meant for the person who asks:

```js
function invoke() {
  const me = caller.invoker();
  if (me === undefined) return [];                  // not signed in
  return (obj.get("entries") ?? []).filter((entry) => entry.for === me);
}
```

`board:show` is what people call. It runs as its caller, and its script also holds the `hostCode` function from
[Distinguishing host errors](#distinguishing-host-errors-both-scripting-tiers):

```js
function invoke() {
  let mine = null;                                  // null: not shown this way
  try {
    mine = JSON.parse(compose("board:mine"));
  } catch (e) {
    if (hostCode(e) !== "forbidden") throw e;
  }
  return { title: "Message board", mine };
}
```

```sh
curl -g -X POST -H 'Content-Type: text/javascript' --data-binary @mine.js \
  'localhost:8080/act/modules?verb=board:mine&kind=function&lang=text/javascript&runs_as=owner&invoker=1&exec=public'
curl -g -X POST -H 'Content-Type: text/javascript' --data-binary @show.js \
  'localhost:8080/act/modules?verb=board:show&kind=function&lang=text/javascript&calls=board:mine&exec=public'
```

`board:mine` admits `public` because `board:show` calls it as the caller. A `board:show` that ran as its owner would
need only `execute` for the owner. When another account's verb composes `board:show`, the read in `board:mine` is
refused and `board:show` answers without the entries. The `catch` does not learn the name, so do nothing there
that depends on knowing who asked.

A public helper that only speaks or reads for its caller uses `subject()`, not `invoker()`. A helper that reads
`invoker()` stops working behind other people's verbs unless they are listed in `invokerVia`. In a verb that runs
as its caller, `subject()` names the caller whoever composed it. Where a list admits such a verb because of who
wrote it, as a [publish list](http-api.md#who-may-publish-to-a-topic) does with `code:owner`, it does more than its
caller could, so ask `invoker()` there.

### When the caller scopes your writes

A caller can send `Restact-Write-Scope` (feature `invocation-write-scope`) to bound every write of a call to a list of object path prefixes, or to none. A verb sees nothing new: a write outside the scope, in the verb or in any verb it composes, comes back as the ordinary `forbidden` error, decided from the path alone, so an existing and an absent object answer alike. This covers `set`, `set-at`, `set-at-if`, `update-at`, `update-at-if`, `remove`, `remove-at`, the byte and subject writes, object creation and `event.publish` (the topic is the target). The verb cannot read, widen or drop the scope. Two more refusals follow from it, both `forbidden`: a scoped caller does not enter a `runs_as=owner` verb owned by someone else (a function included), and a typed connector call (`llm`) is refused unless the caller owns the connector. A verb that needs either has to be called without the scope. Lifecycle hooks and scheduled runs are not bound. See [Write scope](http-api.md#write-scope-invocation-write-scope).

### Publishing to a topic

The event grant lets a verb publish. The owner of the topic's object decides whether it may publish there, and without
a [publish list](http-api.md#who-may-publish-to-a-topic) only the owner and code the owner wrote may. Create the object
before you publish to it. A redeploy with a delegated token stops the code from matching a `code:` entry until its
owner saves it again. A verb that publishes a topic and a payload taken from its input lets anyone who may run it
publish wherever its code is admitted, so fix the topic in the code and check the payload.

## Link to an object or a verb

When your verb returns a link, ask the server for the API root. That keeps
the link valid even if you move the verb to a server with a different URL prefix.

```js
function invoke(input) {
  return { next: apiRoot() + "/orders/17" };   // "/act/orders/17" on restactd
}
```

The call is `apiRoot()` in JavaScript, `api_root()` in Python and `restact_sdk::api_root()` in Rust (`host.api-root` in
the WIT). Every verb may make it: a function or an action, called by a request, composed by another verb, or run by a
hook or a schedule. All of them read the same value.

The value is the path prefix of the server's base URL, then `/act`, with no `/` at its end. restactd has no prefix, so it
is always `/act` here. A server mounted at `/restact` gives `/restact/act`, and the same verb then writes links that work
there. Store an object's path, not the link, because the link changes when the server moves. `obj.getAt`, `compose` and
the other capabilities take the object's path alone, without the API root.

The feature is `host-api-root`, which restactd always advertises. A verb deployed with `requires=host-api-root` is refused
`501` by a server that lacks it.

## Composition

To call another verb from Rust, choose `plugin-compose` or `plugin-object-compose`.
Declare each target at deployment. Here the summarizer calls the word counter
and passes along any error it receives.

```rust
use bindings::rest_act::plugin::compose::invoke as call_verb;

// inside your invoke():
let counted = call_verb("docs:wordCount", text.as_bytes())
    .map_err(|e| InvocationError { code: e.code, message: e.message })?;
```

The same interface has `invoke_limited`, which [limits one call](guides/composition.md#limit-one-call) by compute, time or both.

```sh
# declare the call graph with ?calls=
curl -X POST -H 'Content-Type: application/wasm' --data-binary @summarize.wasm \
  'localhost:8080/act/modules?verb=docs:summarize&kind=action&calls=docs:wordCount'
```

The host rejects undeclared calls with `403`, limits the depth and number of
calls, and detects cycles (`508`). Calls share a request budget and each verb's
capabilities remain restricted.

A function may call only other functions. An action may call either kind.
The host records each target's kind when you save the calling verb. If a
target changes kind, redeploy the caller. A call recorded as a function
that now reaches an action fails with `403` `forbidden-side-effect`.
See [Architecture → Composition](architecture.md#composition).

A verb that traps, or is stopped by its wall, leaves the fuel it burned unknown, so the tenant's fuel quota is charged what was measured plus a ceiling of 120 fuel per nanosecond of its own run time, never more than its grant. At the default wall a wall stop reaches its whole grant, so the cap mainly bounds instant and early traps. The caller that composed it still receives the error and keeps the rest of the shared budget, so catching a callee's trap does not make it cheaper, and a tree whose children trap is bounded by its wall, fan-out and depth rather than by one budget.

The verb you call may be native: a privileged primitive the platform exposes (an indexed
cross-user query, a media transform) that your uploaded verb composes but cannot bypass. This is how
an uploaded feed-ranking or search verb reaches ordered queries: it calls a platform verb like
`feed:candidates` (run as you, so it sees only what you could). It is indistinguishable from calling
any other verb. If you are building the platform, registering those primitives and embedding the
host, see [Embed restactd in a Rust app](building-applications.md).

### Composing under lent authority

A `runs_as=owner` verb lends its owner's authority to every verb it composes. So do a lifecycle hook (to what it composes) and a schedule or subscription firing (to its target and what that composes). A composed verb in such a tree that does not run as its owner runs only if its own owner wrote its current code with their own full credential:

- If someone else wrote it (a holder of a `write` share, or no recorded writer), the call is `503` `unavailable`.
- If its owner's delegated token wrote it, the call is `403` `delegation-bound`.

The verb does not start, nothing of it is charged, and the answer is the same whoever sent the request. The error text names no route, so to find the verb, look at the verbs the call reaches. `ownedByCaller` `false` in discovery on a verb you own is one sign that you did not write all of it (discovery has no owner filter, and it shows `false` on other principals' verbs too), and `GET <route>/history` shows `deployedBy` and `deployedVia` for each save. Neither is complete, since a verb reowned to its writer and an agent that saves unchanged bytes again show neither, so when in doubt save again, with your own credential, each verb you own that the call reaches. Saving a verb records the owner of the verb each of its exact routes reaches now, so check who owns each one first: a verb another principal put at a more specific route is a shadow, and saving would lend it your authority. Your own `runs_as=owner` verb composing your own helpers works as long as you wrote the helpers' code yourself; after anyone else replaces a helper, or an agent working under your grant writes one, save the code again with your own credential (`GET :verb/code`, then `PUT :verb/code` with the same bytes, or deploy it again). A policy or props write does not end it. A helper another owner shares as a library runs when that owner wrote it. Native verbs are exempt; a verb that itself runs as its owner starts its own lending for what it composes. A call made directly, as its caller, is not affected.

The verb must also belong to an owner the lender chose. In such a tree a composed verb that does not run as its owner starts only when its owner is you (the principal whose authority is lent) or the owner that the calling verb recorded for that exact call when you last wrote it. Writing a verb records, for each route in its `calls` that has no `*`, the owner of the definition the route reaches at that moment. A `*:name` pattern records nothing, so it reaches only your own verbs, and a shared library you reach that way is held to the same rule: its own `*:name` calls reach only your verbs, not its owner's. Another principal's verb, whether a pattern found it or the owner of an object defined a more specific one at a route you declared, is refused with `503` `unavailable`. To reach another principal's helper, declare its exact route and write the calling verb after the helper exists, or have the helper run as its owner. Writing the calling verb again records the owners its routes reach then, so first check who owns the verb each route reaches: if another principal deployed a verb at a more specific route (a shadow), naming it would lend it your authority, so change the route instead, which also ends the refusal. A policy or props write keeps the old record, and a verb written before this rule records nothing until it is written again. A schedule or subscription records its target's owner when it is created.

An operator can limit whose code runs with a caller's authority (`RESTACT_TRUSTED_AUTHORS`). If you are not on the list, signed-in callers other than you get `403` from your verb, and your deploy answers with a warning that says so. The verb runs for everyone its policy admits when you deploy it with `runs_as=owner`, or without `object`, `compose`, `event` and `llm`. With `runs_as=owner` it acts with your permissions, so check its inputs and its `execute` policy first.

## JavaScript (server-side, no toolchain)

Upload JavaScript source directly. You don't need `cargo-component` or a build
step. The server stores the source and interprets it on each call in a shared,
trusted QuickJS runner. Wasmtime enforces the same fuel, time and memory
limits as for compiled verbs. The host checks each script's own permissions.

Save this action in a file called view.js. Its `function invoke(input)` reads
the view count, increments it and returns the new count as text.

```js
function invoke(input) {
  const n = Number(obj.get("views") ?? "0") + 1;   // read this.views
  obj.set("views", String(n));                       // write it back
  log(`viewed ${n} times`);                          // host.log
  return `views: ${n}`;                              // string body; an object/array is JSON-stringified
}
```

A script verb answers `application/json` unless it declares another type with `produces`. A verb that returns text sets
`produces=text/plain`, as this one does, and one that returns an object needs nothing.

`obj.get` returns a property as the type it was written with, so a string `"5"` stays a string: narrow it
before arithmetic. The editor stubs (`sdk/js/restact.d.ts`, `sdk/python/restact.pyi`) type a value as
`RestactValue` and `PropertyValue`, so `tsc --checkJs` and Pyright ask for that narrowing.

The host capabilities are available as globals (each bridges to the matching WIT import; per-verb
authority is still gated by `allowed_calls` + the property ACLs + grants + policy):

| Global | Maps to | Notes |
|---|---|---|
| `log(...)`, `console.log(...)`, `console.info`/`debug`/`warn`/`error` | `host.log` | structured logging at the method's level; any number of values of any type, joined with a space (an object as its JSON, an `Error` with its stack; a value that cannot be formatted, such as a cycle or a BigInt inside an object, throws and writes nothing); a line is cut at 64 KiB, and the host drops one over `RESTACT_GUEST_LOG_MAX_BYTES` (4096 bytes, prefix included) |
| `apiRoot()` | `host.api-root` | the path of the API root, `/act` here, for the [links a verb writes](#link-to-an-object-or-a-verb) |
| `compose(verb, input?)` | `compose.invoke` | returns the callee's output string; throws on a compose error |
| `composeLimited(verb, input, {fuel?, wallMs?})` | `compose.invoke-limited` | `compose` with a [limit on this call](guides/composition.md#limit-one-call): at least one, none zero, else `invalid-input`. Throws `call-limit` when the call passes one; passed on, it becomes `cpu-budget` or `timeout`, and what the callee committed stays. Set `wallMs` as well as `fuel` for a verb you do not trust. Feature `composition-limits` |
| `obj.get(name)` | `object.get` | reads `this`'s property (or `undefined` if absent / read-denied) |
| `obj.set(name, value)` | `object.set` | writes it; throws at the call for a write-ACL denial or a `final` property, and for a refused creation (the anchor's `create` or `write` list, the governed-creation gate) or any write under the host's connector prefix; on an existing object the caller may not read, it throws what the same `set` throws on an absent object: the creation refusal, else `not-found` |
| `obj.getAt(path, name)` | `object.get-at` | reads another object's property (ACL-gated) |
| `obj.setAt(path, name, value)` | `object.set-at` | writes another object's property with the verb's effective permissions |
| `obj.remove(name)` / `obj.removeAt(path, name)` | `object.remove`/`remove-at` | removes a property of `this` / another object (authorized as the matching write); throws `property-final` for a set `final` property, and `removeAt` throws `not-found` when no object is stored at `path` |
| `obj.setAtIf(path, name, value, expected)` | `object.set-at-if` | writes only if the property still equals `expected` (`null` means absent); throws `precondition-failed` otherwise (always, without comparing, when the caller may write but not read the property); an HTTP verb's call throws `unsupported-consistency`, since its writes commit only when it returns |
| `obj.updateAt(path, name, value)` / `obj.updateAtIf(path, name, value, expected, compare)` | `object.update-at`/`update-at-if` | writes that never create (feature `object-update`): `not-found` for an absent object; `updateAtIf` writes only if the property `compare` (default `name`) equals `expected` (`null` means not set), else `precondition-failed`; a `null` or `undefined` `value` is `invalid-input` |
| `obj.shape()` / `obj.shapeAt(path)` | `object.shape`/`shape-at` | `{properties, children, verbs}` of `this` / another object |
| `caller.subject()` | `identity.subject` | the effective principal's ID (pairwise by default), or `undefined` when anonymous |
| `caller.subjectKind()` | `identity.subject-kind` | `"pairwise"` or `"real"` |
| `obj.setSubject(name)` / `obj.setSubjectAt(path, name)` | `object.set-subject`/`set-subject-at` | store the effective principal's real subject as text under the [identity disclosure rules](#reading-the-caller-identity). Needs `object-set-subject` and a runner built with it |
| `caller.isAnonymous()` | `identity.is-anonymous` | `true` when unauthenticated |
| `caller.roles()`, `caller.scopes()`, `caller.groups()` | `identity.roles`/`scopes`/`groups` | string arrays (may be empty) |
| `caller.claim(name)` | `identity.claim` | a single scalar token claim, or `undefined` |
| `caller.invoker()` | `identity.invoker` | the principal on whose behalf the whole invocation tree runs; not ambient: ends the verb with `403` unless it was deployed with `?invoker=1` and may ask here ([Who started the call](#who-started-the-call)); `undefined` when nobody is signed in |
| `publish(topic, name, data?)` | `event.publish` | publishes an event; gated by the event grant and the topic's [publish list](http-api.md#who-may-publish-to-a-topic), throws when denied; an HTTP verb's events are held until its writes commit and dropped when they are discarded |
| `obj.query(options)` | `object.query` | a page of objects under a path prefix that is empty or ends in `/` (any other prefix, or one no object path can begin with, fails the call with `invalid-input`), ACL-filtered (feature `verb-object-query`); Python: `obj.query(prefix=..., order_by=..., limit=..., cursor=...)` returning a page with `.objects` and `.cursor` |
| `obj.querySelect(options)` | `object.query-select` | `obj.query` whose rows carry only `options.properties`, a required array of names that may be empty (feature `verb-object-query-select`) |
| `obj.path()` | `object.path` | the concrete path of the object the verb is bound to, or `null` when unbound |
| `caller.actor()` | `identity.actor` | feature `identity-actor`, ambient: the string `delegated` when a delegation bounds this frame (the actor's real id on a disclosing host), else `undefined` |

The JavaScript runner also provides `TextEncoder`, `TextDecoder`, `URL`, `URLSearchParams`, `structuredClone`, `crypto.getRandomValues`, `crypto.randomUUID`, `self`, `navigator.userAgent` and `reportError`, which bridge to nothing and need no grant; [Write verbs in JavaScript](guides/javascript.md#web-platform-globals) has their limits and the names left out (`fetch`, timers, `Buffer`, `crypto.subtle`, streams).

Deploy the source the same way as a component. The `Content-Type` declares the
language. On `POST /act/modules` a `lang` query parameter, when sent, decides instead:

```sh
# As a new route (POST /act/modules), declaring the source language:
curl -gX POST -H 'Content-Type: text/javascript' --data-binary @view.js \
  'localhost:8080/act/modules?verb=profiles/{id}:view&kind=action&lang=text/javascript&produces=text/plain'   # -> 201

# Or as a verb's code property after the route exists:
curl -gX PUT -H 'Content-Type: text/javascript' --data-binary @view.js \
  'localhost:8080/act/profiles/{id}:view/code'                                            # -> 204
```

`GET …:verb/code` with `Accept: text/javascript` returns the stored source (the source representation
of the verb; there is no compiled twin, since the executable is the shared runner). The JavaScript tier is
optional: it is present only when the host was started with the runner
(`scripts/build-js-runner.sh`; `RESTACT_JS_RUNNER_WASM`). When it's absent, discovery omits
`text/javascript` and an upload with `?lang=text/javascript` returns `415`. Check
`acceptedSourceLanguages` in the [discovery document](http-api.md) (`/.well-known/restact`).

A source upload is syntax-checked at deploy by a compile-only parse; a script that does not parse is
rejected up front with `422` (`restact_code: invalid-source`), carrying the engine's message, rather
than a `201` that only fails at first invoke. Runtime errors (reference errors, thrown values) still
surface at invoke as `script-error`; [Errors](reference/errors.md#a-failed-verbs-runtime-message) says
where to read them.

### Distinguishing host errors (both scripting tiers)

A host-capability error, such as a denied write or a failed compare-and-swap, is thrown as an ordinary
catchable exception (`Error` in JS, `RuntimeError` in Python). Catching one does not always save the call:
[a write refused by a declared property's `acl` or `final`](#a-refused-write-of-a-declared-property-ends-the-call)
ends it anyway. The exception has no `.code` property. The structured code travels inside the message, delimited by
SOH (`U+0001`), written `\u0001` below:

```text
\u0001restact-host-error\u0001<code>\u0001<message>
```

The obvious-looking test never matches:

```js
catch (e) { if (e.code !== "precondition-failed") throw e; }   // WRONG: e.code is always undefined,
                                                               // so this always rethrows and a retry
                                                               // loop never retries even once.
```

Parse the message instead:

```js
function hostCode(e) {                       // -> "precondition-failed" | "forbidden" | … | null
  const m = String((e && e.message) || "");
  return m.startsWith("\u0001restact-host-error\u0001") ? m.split("\u0001")[2] : null;
}
```

```python
def host_code(e):                            # -> str | None
    m = str(e)
    return m.split("\u0001")[2] if m.startswith("\u0001restact-host-error\u0001") else None
```

The runners read the tag from the message of the exception that finally propagates, whatever built
it ([js-runner](../examples/js-runner/src/lib.rs) and [py-runner](../examples/py-runner/src/lib.rs)
mirror each other). A script can therefore return any code, as a Rust verb can: rethrowing the
original exception, or an `Error` built from its `message`, keeps the code and the status that goes
with it, and a message that carries a tag you wrote yourself is reported under that code, provided
the code is a lower-kebab-case token of at most 64 bytes. Any other code, such as `Not_Found` or
one longer than 64 bytes, is reported as `invalid-input` with its message kept. The code ends at the
first `\u0001` after it, and anything past that is part of the message. An exception without a tag,
or with one whose code has no `\u0001` after it, is reported as `script-error`.

Every host-reserved code other than the four a verb may raise is asserted by the host, and a
script that builds its tag by hand is answered `invalid-input`:

- A reserved code reaches the request's caller only when the host recorded raising it in the same
  request (`delegation-bound` and `verb-unlinkable` are examples), and the caller sees the host's
  detail. A composing verb sees a forged code as `invalid-input` at the callee's boundary, but can
  still receive a real refusal from a callee, so treat a reserved code from a composed call as a
  refusal like any other code.
- The runners also refuse a hand-built tag for `cpu-budget`, `memory-limit` and
  `internal`, which only the runner or the host raises, and for `script-error`, the code of an
  uncaught exception.
- `verb-not-deployed` means that no verb is deployed at the route the caller named. A verb that
  ran cannot produce it: the host answers that verb's caller `not-found` and keeps the message, at
  every level of a composition.

When a verb composes another only if one is deployed (a veto, an extension point), catch the call
and treat `verb-not-deployed`, and only that code, as absence. Any other failure, `not-found`
included, can come from a deployed verb that refused, so it is a refusal:

```js
try {
  compose(String(id) + ":accept", proposal);   // a veto that returns normally accepts
} catch (e) {
  if (hostCode(e) !== "verb-not-deployed") throw e;   // any other failure refuses the change
}
```

A target built from input should be validated first. A well-formed route is answered truthfully
as absent, and a target with a `.`, `..`, `@` or empty path segment is answered `not-found`, which
refuses.

Rust verbs are unaffected. In Rust the error crossing the WIT boundary is a structured
`invocation-error` record, so `e.code` is a real field and the
[object-data examples above](#acting-on-object-data) (`InvocationError { code: e.code, … }`) are
correct as written. The scripting tiers cannot carry a second field across a thrown exception,
which is why the code is folded into the message there.

### Caveats and operational notes

The JavaScript tier is interpreted, and a few properties follow from that design:

- Text in, text or bytes out. A script's `invoke(input)` receives the request input decoded as UTF-8,
  with each ill-formed sequence replaced by U+FFFD (so binary input is not preserved), and `""` when
  there is no input. Its return value becomes the body: a `Uint8Array` or `ArrayBuffer` is sent as
  raw bytes, a string passes through, `null`/`undefined` is an empty body, and anything else is
  JSON-stringified. A function or symbol has no JSON text and gives an empty body; a BigInt or a
  value with a cycle fails the call `422` `script-error`. Compose results are decoded as UTF-8. To
  accept binary input, author the verb in Rust.
- `invoke` may be `async`. Queued promise jobs (a `.then` or `await` continuation, `queueMicrotask`) run to completion inside the call,
  and an `async` entry answers its resolved value. An unhandled rejection when the queue is empty, a job that throws, and an entry promise that never settles end the call `422` `script-error`; an entry that throws runs no job. A tagged error keeps its own code there: a rejection reason or a job's error that carries a code answers with that code, as it does when the entry throws it. Jobs the script's top level queued run before the entry is called, and a rejection from them must be handled by then or the call fails, and jobs queued while the answer is read (a `toJSON`, a getter) run before the call answers. A `FinalizationRegistry` cleanup callback runs as an ordinary job when the collector queued it, at a time the engine chooses.
- An uncaught exception is a `422` `script-error` with a fixed `detail`. Its message and source
  position are in [`restact_failure`](reference/errors.md#a-failed-verbs-runtime-message), sent only to
  a caller who may replace the verb's code. When a lifecycle hook, a schedule or a
  subscription firing fails they go to the host's log too, so don't put secrets in error messages. To tell every caller something, return an error with a code the verb may raise.
- The source is parsed on every invoke. There is no persistent bytecode cache; each invocation
  re-evaluates the stored script. Keep hot scripts small.
- The runner is trusted (TCB). Every JS verb shares the one runner component, so a script's
  capability surface is enforced by the host's runtime gates (`allowed_calls`, property ACLs, grants,
  policy), not by a per-verb WIT world. The runner is built from a network-fetched WASI SDK; its
  content hash is reproducible only when the build is pinned (the runner's `Cargo.lock` is committed
  and `rquickjs` is pinned to an exact version). The build maps its checkout path and `CARGO_HOME`
  out of the artifact, so the same pinned toolchain produces the same runner bytes from any checkout
  path, and a local build reproduces the release runner. A checkout path containing whitespace can't
  be mapped; the script warns.

## Python (server-side, no toolchain)

Upload Python source directly, without `cargo-component` or a build step.
The host stores the source and uses a shared, trusted monty runner to
interpret it on each call. Wasmtime enforces the same fuel, time and memory
limits as for compiled verbs. The host checks each script's own permissions.

Save this action in a file called view.py. Its `def invoke(input)` increments
a numeric counter and returns a dictionary.

```python
def invoke(input):
    v = obj.get("count")                     # read this.count
    n = (v if isinstance(v, int) else 0) + 1
    obj.set("count", n)                      # write it back
    return {"count": n}                      # dict body; JSON-serialized
```

The default response type, `application/json`, fits the dictionary above. If your verb returns a `str` containing plain text, deploy it with `produces=text/plain`.

The host capabilities are available (each bridges to the matching WIT import; per-verb authority is
still gated by `allowed_calls` + the property ACLs + grants + policy):

| Capability | Maps to | Notes |
|---|---|---|
| `log(msg)` | `host.log` | structured logging |
| `api_root()` | `host.api-root` | the path of the API root, `/act` here, for the [links a verb writes](#link-to-an-object-or-a-verb) |
| `compose(verb, input)` | `compose.invoke` | returns the callee's output string; raises on a compose error |
| `compose_limited(verb, input="", fuel=None, wall_ms=None)` | `compose.invoke-limited` | `compose` with a [limit on this call](guides/composition.md#limit-one-call): at least one, none zero, else `invalid-input`. Raises `call-limit` when the call passes one; passed on, it becomes `cpu-budget` or `timeout`, and what the callee committed stays. Set `wall_ms` as well as `fuel` for a verb you do not trust. Feature `composition-limits` |
| `obj.get(name)` | `object.get` | reads `this`'s property (or `None` if absent / read-denied) |
| `obj.set(name, value)` | `object.set` | writes it; raises at the call for a write-ACL denial or a `final` property, and for a refused creation (the anchor's `create` or `write` list, the governed-creation gate) or any write under the host's connector prefix; on an existing object the caller may not read, it throws what the same `set` throws on an absent object: the creation refusal, else `not-found` |
| `obj.get_at(path, name)` | `object.get-at` | reads another object's property (ACL-gated); note the snake_case name (vs JS `getAt`) |
| `obj.set_at(path, name, value)` | `object.set-at` | writes another object's property with the verb's effective permissions |
| `obj.remove(name)` / `obj.remove_at(path, name)` | `object.remove`/`remove-at` | removes a property of `this` / another object (authorized as the matching write); raises `property-final` for a set `final` property, and `remove_at` raises `not-found` when no object is stored at `path` |
| `obj.set_at_if(path, name, value, expected=None)` | `object.set-at-if` | compare-and-swap write; raises with `precondition-failed` when the current value is not `expected` (`None` means absent); always, without comparing, when the caller may write but not read the property |
| `obj.update_at(path, name, value)` / `obj.update_at_if(path, name, value, expected=None, compare=None)` | `object.update-at`/`update-at-if` | writes that never create (feature `object-update`): `not-found` for an absent object; `update_at_if` writes only if the property `compare` (default `name`) equals `expected` (`None` means not set), else `precondition-failed`; a `None` `value` is `invalid-input` |
| `obj.path()` | `object.path` | the concrete path of the bound object, or `None` |
| `obj.query(prefix=None, order_by=None, descending=False, predicate=None, limit=None, cursor=None)` | `object.query` | one ACL-filtered page: `.objects` (rows with `.path`/`.properties`/`.order_value`) and `.cursor` (`None`, or pass it back as `cursor=`); a `prefix` that is not empty and does not end in `/` fails the call with `invalid-input` |
| `obj.query_select(prefix, properties, order_by=None, descending=False, predicate=None, limit=None, cursor=None)` | `object.query-select` | `obj.query` whose rows carry only the names in `properties`, which may be empty (feature `verb-object-query-select`) |
| `obj.shape()` / `obj.shape_at(path)` | `object.shape`/`shape-at` | a dataclass with `.properties`/`.children`/`.verbs` |
| `caller.subject()` | `identity.subject` | the effective principal's ID (pairwise by default), or `None` when anonymous |
| `caller.subject_kind()` | `identity.subject-kind` | `"pairwise"` or `"real"` |
| `obj.set_subject(name)` / `obj.set_subject_at(path, name)` | `object.set-subject`/`set-subject-at` | store the effective principal's real subject as text under the [identity disclosure rules](#reading-the-caller-identity) |
| `caller.is_anonymous()` | `identity.is-anonymous` | `True` when unauthenticated |
| `caller.roles()`, `caller.scopes()`, `caller.groups()` | `identity.roles`/`scopes`/`groups` | lists of strings (may be empty) |
| `publish(topic, name, data)` | `event.publish` | publishes an event; gated by the event grant and the topic's [publish list](http-api.md#who-may-publish-to-a-topic), raises when denied |
| `caller.claim(name)` | `identity.claim` | a single scalar token claim, or `None` |
| `caller.actor()` | `identity.actor` | the string `delegated` when a delegation bounds this frame (the actor's real id on a disclosing host), else `None` |
| `caller.invoker()` | `identity.invoker` | the principal on whose behalf the whole invocation tree runs; not ambient: ends the verb with `403` unless it was deployed with `?invoker=1` and may ask here ([Who started the call](#who-started-the-call)); `None` when nobody is signed in |

The `obj` and `caller` methods, `compose`, `compose_limited`, `publish` and `llm.complete` check
their arguments before they call the host. A missing argument, a value that is not a string where
one is required (`None` included), an extra positional argument or an unknown keyword raises
`invalid-input`. Each argument may also be passed by its WIT name (`name`, `path`, `value`, `verb`,
`input`, `topic`, `data`; `req` for `llm.complete`). The `input` of `compose` and `compose_limited`
and the `data` of `publish` may be left out, and then read as empty. If one is given it must be a
string, and `None` is not a string: `compose("v", None)` and `compose_limited("v", None,
wall_ms=50)` raise `invalid-input`. The optional arguments of `set_at_if`, `update_at_if`, `query`
and `query_select`, and the `fuel` and `wall_ms` of `compose_limited`, read `None` as omitted. The
`prefix` of `query_select` must be given, and `None` there is the whole store. A
limit must be an int; a bool or a float raises `invalid-input`. A method belongs to its own object,
so `caller.get(...)` or `obj.subject()` raises `AttributeError`. The JavaScript tier also throws on a missing or non-string argument.

Deploy the source the same way as a component. The `Content-Type` declares the
language. On `POST /act/modules` a `lang` query parameter, when sent, decides instead:

```sh
# As a new route (POST /act/modules), declaring the source language:
curl -gX POST -H 'Content-Type: text/x-python' --data-binary @view.py \
  'localhost:8080/act/modules?verb=profiles/{id}:view&kind=action&lang=text/x-python'   # -> 201

# Or replace an existing verb's code in place (here the `Content-Type` selects the language):
curl -gX PUT -H 'Content-Type: text/x-python' --data-binary @view.py \
  'localhost:8080/act/profiles/{id}:view/code'                                          # -> 204
```

`GET …:verb/code` with `Accept: text/x-python` returns the stored source (the source representation
of the verb; there is no compiled twin, since the executable is the shared runner). The Python tier is
optional: it is present only when the host was started with the runner
(`scripts/build-py-runner.sh`; `RESTACT_PY_RUNNER_WASM`). When it's absent, discovery omits
`text/x-python` and an upload with `?lang=text/x-python` returns `415`. Check `acceptedSourceLanguages` in the
[discovery document](http-api.md) (`/.well-known/restact`).

A source upload is syntax-checked at deploy by a parse-only validation (like the JS tier, not
type-checking); a script that does not parse is rejected up front with `422`
(`restact_code: invalid-source`), carrying the engine's message, rather than a `201` that only fails
at first invoke. Runtime errors still surface at invoke as `script-error`.

### Caveats and operational notes

The Python tier is interpreted, so the same properties as the JS tier apply:

- Text in, text or bytes out. A script's `invoke(input)` receives the request input as a string,
  decoded as in the JavaScript tier, and its return value becomes the body: `bytes` are sent
  unchanged, a `str` passes through, a `dict`/`list`/number/`bool` is JSON-serialized, and `None` is
  an empty body. The [Python guide](guides/python.md#a-function-you-can-call-with-get) lists what
  other values become. To accept binary input, author the verb in Rust.
- An uncaught exception is a `422` `script-error` with a fixed `detail`, and its message and line are
  in `restact_failure` under the same rule as in JavaScript.
- The source is parsed on every invoke. There is no persistent cache; each
  invocation re-evaluates the stored script. Keep hot scripts small.
- The runner is trusted (TCB). Every Python verb shares the one monty runner component, so a
  script's capability surface is enforced by the host's runtime gates (`allowed_calls`, property
  ACLs, grants, policy), not by a per-verb WIT world.

## HTTP verbs (status, header fields and redirects)

A verb answers `200` with its output as the body unless it says otherwise. A verb deployed with `http=true` can
read the request that started it and shape its own HTTP response: the status, a small set of header fields, a
`Location` and the content type. Use it when the caller is a browser, a webhook sender or any client that cares
about `201 Created`, `404`, a redirect or a download name. The host offers this when discovery lists
`verb-http-handler` in `service.features`, which a default host does and an operator removes with [`RESTACT_VERB_HTTP_HANDLERS=off`](configuration.md); on a host that does not, `http=true` is refused `400` naming it, and a
component that imports `request` or `response` is refused `403` `disallowed-import`. The HTTP Verbs draft defines the rules; this page is how to meet them.

### Declare it at deploy

`http=true` turns the feature on for one verb. Four more parameters need it:

| Parameter | Meaning |
|---|---|
| `request_headers` | Request header fields the verb reads: a comma list of at most 16 names, matched case-insensitively. Each must be in the host's ceiling, which is `service.httpVerbs.requestHeaders` in discovery; the operator widens it with [`RESTACT_VERB_HTTP_REQUEST_HEADERS`](configuration.md). A name outside it, or one the host never lets a verb read (credentials, proxy assertions, the headers the host reads identity from), is `400` naming `request_headers`. |
| `request_query` | Query parameters the verb reads (feature `verb-http-query`, offered with `verb-http-handler`): a comma list of at most 16 names, each 1 to 64 of `A-Z a-z 0-9 . _ ~ -`, case-sensitive, never `input`, `access_token` or a name that starts with `_`. `*` as an entry makes the verb accept and drop every parameter it did not declare (it still cannot read them). A verb that declares none, and has no `*`, is refused a call that carries any parameter but `input`. An accessor also answers requests to the bare object path, so its `request_query` decides what such a request may carry; a `:list` that pages declares `pageSize,pageToken`. Refused with `verify` (a signature covers the body, not the query), and an accessor may not name `meta`, `raw`, `scope` or `after`. |
| `http_produces` | Media types the verb may set as its content type, besides its `produces` type: at most 16, each one type. The types only the server writes (`application/problem+json`, `application/problem+xml`, `text/event-stream`) are refused. |
| `redirects` | `none` (the default), `same-origin` or `listed-origins`. It grants `302` (a function) or `303` (an action), and with `listed-origins` an absolute `https` `Location` to an origin the operator listed ([`RESTACT_VERB_HTTP_REDIRECT_ORIGINS`](configuration.md)). Accessor verbs take only `none`. |

```sh
restact deploy make.js --verb 'demo:make' --kind action --exec public \
  --http --request-header accept-language --request-query tag --request-query limit --http-produces text/plain
```

The same deploy over HTTP is `POST /act/modules?verb=demo:make&kind=action&exec=public&lang=text/javascript&http=true&request_headers=accept-language&request_query=tag,limit&http_produces=text/plain`.
A code replacement and a rollback keep the declaration; a profile deployment states it again, except that a verify-gated verb keeps it until `verify=none`.

### Read the request

In addition to the usual input, an HTTP verb can read the method, declared headers and declared query parameters.

- `request.method()` is the method of the request that started this frame: `GET` for a function, `POST` for an
  action, or the data-plane method (`PUT`, `PATCH`, `DELETE`) when the verb is an accessor. A frame that no
  request started, such as a composed call or a hook, sees `GET` or `POST` by its kind. In a JavaScript or
  Python verb deployed without `http=true`, calling it ends the call `500` `trap`. A verb that composes such a
  verb receives `trap` from `compose` and may catch it; the trap ends only the callee. The message that names
  the call and `http=true` is in [`restact_failure.message`](reference/errors.md#a-failed-verbs-runtime-message).
- `request.header(name)` is the value of a header field the verb declared in `request_headers`, or none when the
  request does not carry it. A name that was not declared is an error (`invalid-input`) that names
  `request_headers`. A field sent twice is `400` before the verb runs, except `accept` and `accept-language`, which
  join; a value with a byte other than visible ASCII, space or tab is `400`. Values are trimmed.
- `request.query(name)` (JavaScript `request.query(name)`, Python `request.query(name)`, Rust SDK `http::request::query`) is the first
  value of a query parameter the verb declared in `request_query`, decoded, or none when the request lacks it.
  `request.queryAll(name)` (Python `query_all`, Rust `query_all`) is every value in the order sent, or an empty list. A
  repeated parameter is accepted, so a verb that wants exactly one reads `queryAll` and refuses for itself. A name that
  was not declared is an error (`invalid-input`) that names `request_query`, and so is any `*`-dropped name: `*` lets
  the call through, it does not let the verb read. A frame that no HTTP request started (a composed call, a hook, a
  registration) sees no query, so `query` returns none and `queryAll` an empty list for a declared name there.
  `input` is not a declared name: a function reads it as its input, an action's input is the body.

**What the host refuses before your verb runs.** A call whose query holds a name that is not `input`, not declared and
not covered by `*` is `400` and the verb does not run, as is `access_token`, a name that starts with `_`, a declared
parameter whose value is not UTF-8, and `?input=` on an action. A function that produces `text/html` is shared as a
link, and a shared link often gains a tracking or cache-busting parameter (`?utm_source=…`, `?v=2`): declare `*`, or the
link is `400`. The deploy answer warns when an HTML function has no `*`. See [HTTP API](http-api.md#query-parameters-on-a-verb-call).

If the host's ceiling is later narrowed below a stored verb's declaration, the verb answers `501` until it is redeployed, naming the field unless the host now denies it.

### Shape the response

Call the setters, then return the body as usual. Each call is checked when you make it, and the whole response
is checked again when the verb returns.

| Setter | Rules |
|---|---|
| `set-status` | A function may answer `200`, `204`, `400`, `403`, `404`, `409`, `410`, `415`, `422` and, with a `redirects` grant, `302`. An action may also answer `201` and `202`, and `303` (not `302`) with a grant. Everything else is refused: a `1xx`, `3xx` other than the one above, `401`, `407`, `408`, `429`, `5xx` and the rest, because the host speaks for its own errors, quota and credentials. |
| `set-header` | Only `Content-Disposition`, `Cache-Control`, `Content-Language` and `Location`; a repeat call for a name replaces the earlier value. Values are visible ASCII, space and tab, at most 8192 bytes together counting names. The host rebuilds `Content-Disposition` itself (an RFC 8187 `filename*` carries a non-ASCII name) and never echoes your text. An empty file name is no name and is never refused, and a non-empty `filename*` wins over `filename`. The host checks every file name the value carries, including one it does not send, and refuses a file name with a slash, backslash, quote or percent sign, a control, format, private-use or unassigned character, a line or paragraph separator, a space other than U+0020, or more than 255 bytes. A function's `Cache-Control` may hold only `no-store` and `must-revalidate`; an action sets none, since the host answers `no-store`. |
| `set-content-type` | One media type from `produces` or `http_produces`, parameters allowed. With none set, the response is the `produces` type, which is `application/json` for a script verb deployed without one. That default goes when a component replaces the script, so a component that sets `application/json` needs it declared. |

Whole-response rules:

- `204` has no body. `Location` comes only with `201`, `302` or `303`, `302` and `303` need one, and `202` never
  has one. (`202` here is the verb's own answer; it is not the asynchronous-operation `202`, and
  `Prefer: respond-async` is ignored for an HTTP verb.)
- A `Location` is a path (`/act/notes/7`), a relative reference (`orders/17`) or, under `redirects=listed-origins`, an
  absolute `https` URL whose origin the operator listed ([`RESTACT_VERB_HTTP_REDIRECT_ORIGINS`](configuration.md)). The
  host re-parses it, sends the normalized form it checked, never your text. A path that resolves to another host,
  such as `//evil.example`, `/.//evil.example` or `/\evil.example`, is refused under every grant, and a `Location`
  longer than 2048 bytes is too. `same-origin` admits only a path or a relative reference.
- A relative reference (feature `verb-relative-location`, offered with `verb-http-handler`) is not empty, does not
  start with `/`, and holds no backslash, space, control character or `%2F`/`%5C` (any case). The host resolves it
  against the URL of the request, as a browser would, and sends the resolved path, query and fragment: from
  `POST /act/orders:place`, `orders/17` is sent as `/act/orders/17`, `17?x=1#y` as `/act/17?x=1#y` and `../../x` as
  `/x`. It is refused when the result leaves the origin or begins `//` (`..//evil.example/` from
  `/act/orders:place`). A reference whose first segment holds `:` reads as a scheme, so it is refused
  (`invalid-verb-response`, the detail saying to begin it with `./`): write `./orders:view`, not `orders:view`. The
  2048-byte bound applies to your value, not to what it resolves to.
- A frame the request did not start (a composed call, a hook, an accessor, the `/mcp` facet) resolves a relative
  reference against the URL a request to its own route would have: the route with its characters percent-encoded
  and no query. A `Location` set there is checked and sent as it is in the root frame.
- A refused setter makes the whole call fail `500` `invalid-verb-response`. Its detail names the rule and the
  field, never the value you gave. The first refusal sticks, even when the script catches it. A trap of
  the call itself or a resource limit still wins: a call that then runs out of CPU or memory, or does not catch a limit error such
  as an oversized `getBytes`, answers `429` `cpu-budget` or `507` `memory-limit`.
- A status of `400` or more discards what the call buffered: its writes, the hooks they would have fired and its
  events. The body is still sent, so a `404` can say why.

### Scripts: `handle`

A JavaScript or Python verb defines `handle(input)` in place of `invoke(input)` and returns the response. In
JavaScript a global `handle` that is not a function counts as not defined, so the host calls `invoke`. In Python
any top-level `handle` is called, and one that cannot be called fails the call with `script-error`.

| Member | Meaning |
|---|---|
| `status` | An integer status. Absent keeps what `response.setStatus` set; present replaces it. |
| `headers` | An object of header names to strings. `content-type` goes to the content-type setter, every other name to the header setter, so each passes the same rules. |
| `body` | What `invoke` may return: a string, an object (sent as JSON) or bytes. |

Any other key (for example `statusCode`, or a JavaScript symbol key) is `500` `invalid-verb-response`. Returning `undefined` (Python `None`) is
the same as `{}`, so a `handle` that only calls the setters works. A verb deployed without `http=true` never has
`handle` called, and the `request` and `response` globals exist in both modes, but only an `http=true` verb may call any of them; in a verb deployed without `http=true`, a call of `request.method()`, `request.header`, `request.query`, `request.queryAll` or a setter ends the call `500` `trap`. The globals are `request.method()`,
`request.header(name)`, `request.query(name)`, `request.queryAll(name)` (Python `query_all`), and `response.setStatus(n)`, `setHeader(name, value)`, `setContentType(type)` (Python:
`set_status`, `set_header`, `set_content_type`). The editor stubs are `sdk/js/restact.d.ts` and
`sdk/python/restact.pyi` (in a release, under `share/restactd/types/`). In JavaScript `handle` and `invoke` may be `async`: queued promise jobs run to completion inside the call, and the resolved value of an `async` `handle` is checked and applied like a synchronous return. Queued work that fails the call (an unhandled rejection, a job that throws, an entry promise that never settles) ends it `422` `script-error`, and writes made before the failure are kept or discarded exactly as for a thrown error. Python entry points are synchronous. An `async def invoke` that is the script's last top-level binding of `invoke` is refused at upload (`422` `invalid-source`) when the script has no usable `handle`, and an `async def handle` likewise when it binds no `invoke`; a decorated one is left to the call. An entry point that returns a coroutine anyway (one bound another way, or the `async def handle` of an HTTP verb) fails the call with `422` `script-error`, and so does one that returns `asyncio.gather(...)`. Drive coroutines with `asyncio.run(...)` inside a plain `def`.

### JavaScript example: create a note and answer `201`

Save this action in make.js. It stores each note in a child object and sends
its URL back to the caller. An empty body returns HTTP 422 before the action
changes the counter. Use a fresh local server for the requests below.

```js
// make.js: an action on `demo`, declared with http=true and request_headers=accept-language.
function handle(input) {
  if (input === "") {
    return { status: 422, headers: { "content-type": "text/plain" }, body: "send the note text" };
  }
  const n = Number(obj.get("count") || 0) + 1;            // numbers each note
  obj.set("count", n);
  obj.setAt("demo/notes/" + n, "text", input);            // the new resource is a child object
  const lang = request.header("accept-language");        // null when the request has none
  return {
    status: 201,
    headers: { "location": "/act/demo/notes/" + n, "content-type": "text/plain" },
    body: lang === null ? "created" : "created (" + lang + ")",
  };
}
```

```sh
curl -gX PUT -H 'Content-Type: application/json' -d '{}' localhost:8080/act/demo        # the object the verb is bound to
curl -gX POST -H 'Content-Type: text/javascript' --data-binary @make.js \
  'localhost:8080/act/modules?verb=demo:make&kind=action&exec=public&lang=text/javascript&http=true&request_headers=accept-language&http_produces=text/plain'
curl -si -X POST -H 'Accept-Language: en' --data 'buy milk' localhost:8080/act/demo:make
# HTTP/1.1 201 Created, Location: /act/demo/notes/1, Cache-Control: no-store, body "created (en)"
```

### Python example: a function with a `404`

This independent example looks for a text property on the bound object.
It returns HTTP 404 if the property is missing or the caller can't read it.
The previous action stored notes in child objects, so those notes won't
appear in this lookup.

```python
# lookup.py: a function on `demo`, declared with http=true and http_produces=text/plain.
def handle(input):
    value = obj.get("note")
    if value is None:
        return {"status": 404, "headers": {"content-type": "text/plain"}, "body": "no note yet"}
    response.set_header("Content-Language", "en")
    return {"headers": {"content-type": "text/plain"}, "body": value}
```

Deploy lookup.py on its own route and call it.

```sh
curl -gX POST -H 'Content-Type: text/x-python' --data-binary @lookup.py \
  'localhost:8080/act/modules?verb=demo:lookup&kind=function&exec=public&lang=text/x-python&http=true&http_produces=text/plain'
curl -si localhost:8080/act/demo:lookup
# HTTP/1.1 404 Not Found, body "no note yet"
```

### Rust: the SDK `http` feature

With `restact-sdk` on the `http` feature, `restact_sdk::http` wraps the calls: `request::method()`,
`request::header(name)` and `request::query(name)` (`Result<Option<String>, Error>`), `request::query_all(name)`
(`Result<Vec<String>, Error>`), `response::set_status(u16)`,
`response::set_header(name, value)` and `response::set_content_type(value)`. The world is the smallest curated
HTTP world that holds the rest of your features (`http` alone is `plugin-http-handler`; `http,object` is
`plugin-object-http-handler`; anything with `compose` or `event` is `plugin-object-compose-event-http-handler`). `examples/http-sdk/` is
the working crate:

```rust
use restact_sdk::{export_verb, http, Error, Payload, Verb};

struct HttpSdk;

impl Verb for HttpSdk {
    fn invoke(_input: Payload) -> Result<Payload, Error> {
        http::response::set_status(201)?;
        http::response::set_content_type("text/plain")?;
        Ok(format!("http=true method={}", http::request::method()).into_bytes())
    }
}
export_verb!(HttpSdk);
```

```sh
cargo build --release --target wasm32-wasip2        # in examples/http-sdk
curl -gX POST -H 'Content-Type: application/wasm' --data-binary @target/wasm32-wasip2/release/http_sdk.wasm \
  'localhost:8080/act/modules?verb=demo:make&kind=action&exec=public&http=true&produces=text/plain'
```

A type passed to `set_content_type` must be the verb's `produces` type or one declared in `http_produces`. A
component that imports the setters is refused without `http=true`.

### Other components

Without the SDK, build against the smallest of the four `*-http-handler` worlds in [`wit/http.wit`](../wit/http.wit) that holds the capabilities you import (`plugin-http-handler`,
`plugin-object-http-handler`, `plugin-object-compose-event-http-handler` and `plugin-object-compose-event-llm-http-handler`), with generated
bindings as in [Authoring in Rust without the SDK](#authoring-in-rust-without-the-sdk). The calls are
`request::method()` (a `String`), `request::header(name)` and `request::query(name)`
(`Result<Option<String>, InvocationError>`), `request::query_all(name)` (`Result<Vec<String>, InvocationError>`)
and the three setters `response::set_status(status)`,
`response::set_header(name, value)` and `response::set_content_type(value)`, each returning
`Result<_, InvocationError>`; the body is the `invoke` return. `examples/http-probe/` is a working component. The descriptor reports the HTTP world that extends `plugin`, `plugin-object` or
`plugin-object-compose-event`; any other world is reported as built.

### Accessor verbs

An accessor (`get`, `list`, `create`, `update`, `set`, `delete`) that is an HTTP verb answers the data-plane
request with its own status and header fields. `request.method()` is that request's method. The status table is
narrowed by the accessor's name: `get` and `list` are functions, the others actions; `201` is admitted from
`create` only, `204` from `create`, `update`, `set` and `delete` only, and `302` and `303` from none (`redirects`
must be `none`). A status of `400` or more discards the commit, so the object stays unchanged.

### Caching, validators and replay

- A function answers `Cache-Control: private, no-cache`, plus `no-store` or `must-revalidate` if you set them, and
  `Vary: Authorization` followed by the header names you declared. A verb's own directive is never proof that its
  response does not depend on the caller.
- A function's `ETag` is sent only for a `200`, and `If-None-Match` and `If-Match` are evaluated only then: the tag covers
  the content type, language, disposition and body. It is weak, so `If-Match` passes only with `*`.
- An action answers `Cache-Control: no-store`. With an `Idempotency-Key` the stored response is replayed whole
  (status, header fields, content type and body), but only a response below `400` is stored; an error releases the
  key, except an unknown outcome (a worker lost without a reply under process isolation, a store fault at the commit, when the host can't tell what was written, or on PostgreSQL a claim left with no outcome), whose retry answers `409` `conflict`. A retry while the first call still runs answers `409` `request-in-flight`. See [Idempotency](http-api.md#idempotency).

### Composition, hooks and schedules

An HTTP verb composes functions only: a call to an action, or one admitted only by a `*:` pattern, is refused
`forbidden-side-effect`. `set-at-if` and `update-at-if` are refused in an HTTP verb (`unsupported-consistency`), because its writes
commit when it returns. A composed HTTP verb's header fields and content type are dropped; if it answered `400` or
more, the caller sees an error code that status names (`400`, `415`, `422` `invalid-input`; `403` `forbidden`;
`404`, `410` `not-found`; `409` `conflict`). A hook, schedule or subscription that runs an HTTP verb records the
same failure when it answers `400` or more. A native verb is never an HTTP verb.

### How a client sees it

- `restact call` reports the status and a `Location`: a `201`, or a granted `302` or `303` with a `Location`, exits
  `0` and prints `Location: ...` on stderr; it never follows one. See [the CLI](cli.md#call).
- The remote MCP facet (`/mcp`) and the `restact mcp` bridge answer an HTTP verb's `tools/call` with the status in
  `structuredContent`: `{status, location?, body?}` at every status, where `body` is the verb's JSON value or its
  text. A status of `400` or more is a tool error whose first content item begins `the verb answered NNN`. A body
  that is not valid UTF-8 has no `body` member: it follows as one base64 item (an image or audio item for those
  media types, otherwise an embedded resource). The same facts are in `_meta["restact/http-response"]`
  (`status`, `location`, `contentType`). The bridge never follows a redirect and marks a cross-origin one.
  See [the bridge guide](../cli/docs/mcp/README.md).
- `GET /openapi.json` lists, per operation, the statuses the verb's kind and grant admit (narrowed by an accessor's
  name), the declared request header fields as header parameters (not `Accept`, `Content-Type` or
  `Authorization`, which OpenAPI ignores), the declared query names as query parameters, and a `Location` response header on `302` and `303`.
- A receiver for a signed webhook adds `verify=<scheme>` and `verify_secret=<secret name>`; the host checks the
  signature and the replay guard before the verb runs. See [Receive signed webhooks](guides/webhooks.md).
- Discovery gives the verb an `httpVerb` member (`requestHeaders`, `requestQuery` with `*` last, `produces` with its own type first,
  `redirects`) and lists `request` and `response` in its `interfaces`.

## Language-agnostic uploads

Check which languages the host accepts before uploading. Specify the language
in `Content-Type`, or use `?lang=` on `POST /act/modules` to override that header.
restactd runs WebAssembly components directly and uses a runner component for
each supported scripting language.

- `application/wasm` runs directly.
- `text/javascript` is stored as source and interpreted by the embedded QuickJS runner
  ([above](#javascript-server-side-no-toolchain)); no per-upload compilation.
- `text/x-python` is stored as source and interpreted by the embedded monty runner
  ([above](#python-server-side-no-toolchain)); no per-upload compilation.
- Other source types (for example `text/x-rust`) would be compiled or transpiled to a component *if* the host has a
  sandboxed toolchain. The reference host has none, so these return `415`.

The host stores the original source (and, for the compile path, the compiled WASM,
content-addressed); `GET …:verb/code` honors `Accept` to return the source. Discovery advertises
which source languages a host accepts; an unsupported one returns `415`.

## Deployment gotchas

- With authentication on, object binding defaults to `strict`. In this mode the parent object must exist before you deploy a
  `{id}` verb under it, or the deploy answers `409`.
- A new verb is owner-only. Deploy with `exec=public` (or share it with `PUT …/policy`) for anyone
  else to invoke it.
- Verbs named `list`, `get`, `set`, `create`, `update` and `delete` are accessors: they take over the
  matching data-plane requests on their object instead of being ordinary verbs. An accessor's `request_query`
  also decides which [query parameters](http-api.md#query-parameters-on-an-object-path) such a request may carry:
  declare `pageSize,pageToken` on a `:list` that pages. An accessor is not a
  read boundary: its `execute` policy governs only the method it serves, and every other read of the
  object stays under its `$policy`. When you deploy a `get` or `list` accessor whose `execute` is narrower
  than that read policy, the server can send a `Restact-Warning` header if you manage the resources the check reads ([HTTP API](http-api.md#deploy-a-verb)). Every deploy under one of these names, with accessor dispatch on, also says so in the `warnings` of its answer and in an `accessor-name` member of that header.
- Delete a `{id}` verb with `DELETE /act/<pattern-with-{id}>:verb/code`, using `curl -g` so the braces
  survive.

## Describing a verb (OpenAPI)

To document a verb in an OpenAPI 3.1 spec, use the [`x-restact`](../openapi/) extension: declare
`kind`, `binding`, `capabilities`, `callGraph`, `consistency`, and async support, aligned
field-for-field with the WIT contract. The schema is strict and enforces spec rules as cross-field
constraints (a function can't invoke an action, composition requires `plugin-compose`, accessor
names are the reserved data-method names, etc.). Validate with the script below, which needs the Python packages PyYAML and jsonschema:

```sh
python3 openapi/scripts/validate.py
```

## SDK status

- Rust: the [`restact-sdk`](../sdk/rust/) crate gives you a `Verb` trait, `log`/`compose` helpers and an
  `export_verb!` macro, so a verb builds with plain `cargo build --target wasm32-wasip2`. The
  examples and the smoke suite exercise it end to end.
- JavaScript and Python: host-interpreted tiers that need no toolchain, run by the shared QuickJS
  and monty runners; see the sections above.
- Other languages (TinyGo, C/C++ with the WASI SDK): upload `application/wasm`. It must be a WASI 0.2
  component for a `rest-act:plugin@0.1.0` world, and at most 10 MiB; a larger one is refused `413`
  `payload-too-large`. The host refuses a WASI 0.3 component: `400` `invalid-component` when it uses
  component-model async, which includes importing an interface that has a `stream`, a `future` or an `async func`
  (`wasi:cli/stdout`, `wasi:http`), and `403` `disallowed-import` when every WASI 0.3 import is synchronous. It
  also refuses one that needs garbage collection or WebAssembly exceptions, with `400` `invalid-component`
  ([the refused features](reference/errors.md#an-invalid-component)).
- Python or JavaScript compiled to a component carries its interpreter with it and can be over the 10 MiB
  limit. Use the built-in tiers for those languages: upload the source instead.

See [Write verbs in Rust](guides/rust.md) for the SDK.

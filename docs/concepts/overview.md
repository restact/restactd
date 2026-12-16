# The model in one page

restactd serves objects over HTTP. Each object has data and verbs: small programs you upload that run in a sandbox on the server. You read and write the data with ordinary `GET` and `PUT`, and you run a verb by naming it after the object with a colon.

## An example

This verb counts how many times an object has been viewed. It is JavaScript, so there is nothing to compile.

```js
function invoke(input) {
  const n = Number(obj.get("views") ?? "0") + 1;   // read this object's "views" property
  obj.set("views", String(n));                      // write it back
  return `views: ${n}`;
}
```

Upload it as an action bound to any object under `profiles/`, then call it. A script verb answers `application/json` unless it declares another type, and this one returns text, so it sets `produces=text/plain`:

```sh
curl -gX POST -H 'Content-Type: text/javascript' --data-binary @view.js \
  'localhost:8080/v1/modules?verb=profiles/{id}:view&kind=action&lang=text/javascript&produces=text/plain'

curl -X POST localhost:8080/v1/profiles/ada:view      # views: 1
curl -X POST localhost:8080/v1/profiles/ada:view      # views: 2
curl localhost:8080/v1/profiles/ada                   # the object's data, now holding "views"
```

The verb is deployed once, at the pattern `profiles/{id}:view`. It runs against whichever object you name, here `profiles/ada`, and `obj` is that object's data. A different `profiles/<name>` gets its own counter. The JavaScript tier needs the shared runner component; see [Language tiers](language-tiers.md).

## The pieces

An object is addressed by a path. A path has three forms:

```text
/v1/<obj>                     the object's data
/v1/<obj>:<verb>              run a verb on the object
/v1/<obj>:<verb>/<property>   a property of the verb: code, policy, meta, props, history, rollback
```

A verb is either a function or an action. A function has no side effects and runs on `GET`, so responses can be cached. An action may change state and runs on `POST`. The host enforces the method: `POST` to a function or `GET` to an action returns `405`. See [Verbs, objects and routes](verbs-and-objects.md).

A verb runs inside a WebAssembly sandbox with no authority except what it declares. It cannot open files or sockets. It can write a log line, and, if it imports them, read and write object data or call other verbs. See [Capabilities and budgets](capabilities-and-budgets.md).

By default a verb runs as the caller. Whatever the caller could not do through the HTTP API directly, the verb cannot do either; a verb deployed with `runs_as=owner` runs with its owner's authority instead. The caller also pays: every invocation draws on a fuel, time and memory budget, and a tree of verbs calling verbs shares one. See [Identity and authority](identity-and-authority.md).

A client learns what a server supports from the discovery document at `/.well-known/restact` instead of assuming. Optional features are advertised there, and a request for an optional behaviour the server lacks returns `501`. A component that imports an interface the server does not offer is refused at upload with `403 disallowed-import`. See [Discovery and optional features](discovery.md).

## Where to go next

- To run a verb of your own: [Quickstart](../start/quickstart.md).
- To see how a request is handled: [Request lifecycle](../architecture/request-lifecycle.md).
- To judge the security properties: [Security model](../architecture/security-model.md).

# Introduction

restactd is the reference server for REST:ACT, a protocol that lets HTTP clients upload small sandboxed programs, called verbs, and call them at a URL. This page says what restactd is, how its model fits in your head, and what ships in the repository.

## What restactd is

A REST API fixes its behavior when you deploy the server. If a client needs a new calculation, a new view of the data or a new side effect, someone changes the server and releases it.

restactd moves that step to run time. A client uploads a verb, a small program that runs inside a WebAssembly sandbox, and then calls it like any other resource. The verb can read and write the data of the object it is attached to, call other verbs, and nothing else unless the server grants it.

restactd is not a general function-as-a-service platform, a container runtime or a database. It stores object data so verbs have something to act on, but it is meant to sit next to your data, not replace it. It also does not run arbitrary processes: a verb is a WebAssembly component, or JavaScript or Python source that a trusted runner component interprets inside the same sandbox.

It is built for two kinds of reader. If you build an API and want clients (including AI agents) to add behavior without a server release, restactd is the server to try. If you implement or evaluate the protocol, restactd is the host the [conformance suite](../reference/conformance.md) is developed against.

## The model in 30 seconds

Every request names an object path and, optionally, a verb after a colon:

```http
GET  /v1/greeter:hello?input=Ada    # a function: safe to cache, cannot change state
POST /v1/pages/home:visit           # an action: may change state
GET  /v1/pages/home                 # no verb: the data stored on the object
```

- Object path. `pages/home` names an object. Its data is a set of named properties, each holding a JSON value, which you read and write with `GET` and `PUT`.
- Verb. `:visit` after the path names a verb attached to that object, or to a pattern such as `pages/{id}` that covers many objects.
- Function or action. A function is called with `GET`, may be cached, and the host refuses any write it attempts. An action is called with `POST` and may write.
- Sandbox. Each call runs under a fuel (compute) limit, a time limit and a memory limit. A verb that loops forever is stopped with `429`, not left running.
- Capabilities. A verb sees only the host interfaces it was granted: logging by default, and object data, composition and similar interfaces when the deployment asks for them.
- Run as the caller. By default a verb acts with the authority of whoever called it, so it cannot read or write anything the caller could not. A verb deployed with `runs_as=owner` runs with its owner's authority instead.

[The model in one page](../concepts/overview.md) expands each of these.

## Three ways to write a verb

| Language | How it runs | Toolchain you need |
|---|---|---|
| JavaScript | Stored as source and interpreted by a shared QuickJS runner component | None beyond the server |
| Python | Stored as source and interpreted by a shared runner built on the monty interpreter | None beyond the server |
| Rust (or any language that emits a WASI 0.2 component) | Compiled to a WebAssembly component and uploaded as a binary | A compiler for your language |

All three run under the same limits and reach the same capabilities. [Language tiers](../concepts/language-tiers.md) compares them, and the guides cover [JavaScript](../guides/javascript.md), [Python](../guides/python.md) and [Rust](../guides/rust.md).

## What is in the repository

| Path | What it is |
|---|---|
| `host/` | The restactd server: HTTP surface, sandbox executor, object store and authentication. |
| `cli/` | The `restact` client. Its `restact mcp` subcommand is the bridge that serves a host's verbs as MCP tools for AI agents. See [Use restactd from AI agents](../guides/ai-agents.md). |
| `sdk/rust/` | `restact-sdk`, a Rust crate for writing compiled verbs. |
| `conformance/` | A black-box test suite that runs against any compliant server. See [Conformance suite](../reference/conformance.md). |
| `examples/` | Example verbs in Rust, plus the JavaScript and Python runners. |
| `wit/` | The WebAssembly interface definitions verbs compile against. See [WIT interfaces](../reference/wit.md). |
| `plugins/` | Skills that teach coding agents to use REST:ACT. |

## Project status

restactd is pre-1.0, and its HTTP surface may still change. The WebAssembly interface `rest-act:plugin@0.1.0` freezes at the first release that is not a release candidate, or earlier if a maintainer declares it. After that it only grows, so verbs you compile keep linking. A release candidate does not freeze it, and its release notes say the interface may still change.

The protocol itself is a draft, kept in the [stackumi/restact](https://github.com/stackumi/restact) repository along with the conceptual model and the registries. restactd is one implementation of it. The draft is written as an Internet-Draft and not yet submitted to the IETF.

## Next

[Install](install.md) restactd, then follow the [Quickstart](quickstart.md) to deploy your first verb in five minutes.
